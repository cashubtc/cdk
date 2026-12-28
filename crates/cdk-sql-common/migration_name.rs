use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

const INVALID_PATH_CHARACTER: &str =
    "control, bidirectional formatting, double-quote, and backslash characters are not allowed";
const SUPPORTED_BACKENDS: &[&str] = &["sqlite", "postgres"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlannedMigration {
    pub(crate) source_path: PathBuf,
    pub(crate) relative_path: PathBuf,
    pub(crate) relative_to_out_dir: String,
    pub(crate) prefix: String,
    pub(crate) name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlannedMigrationModule {
    pub(crate) output_file_name: String,
    pub(crate) entries: Vec<PlannedMigration>,
}

pub(crate) fn validate_migration_path(path: &str) -> Result<(), &'static str> {
    if path
        .chars()
        .any(|ch| ch.is_control() || is_bidi_control(ch) || ch == '"' || ch == '\\')
    {
        Err(INVALID_PATH_CHARACTER)
    } else {
        Ok(())
    }
}

pub(crate) fn rust_string_literal(value: &str) -> String {
    format!("{value:?}")
}

const fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
    )
}

fn format_diagnostic_str(value: &str) -> String {
    value.escape_debug().to_string()
}

fn format_diagnostic_path(path: &Path) -> String {
    path.to_string_lossy().escape_debug().to_string()
}

fn validate_path_component(component: &str) -> Result<(), String> {
    if component.is_empty() {
        return Err("empty path component is not allowed".to_owned());
    }
    if component.contains('/') {
        return Err(format!(
            "path component '{}' must not contain '/'",
            format_diagnostic_str(component)
        ));
    }
    validate_migration_path(component).map_err(|reason| {
        format!(
            "invalid migration path component '{}': {reason}",
            format_diagnostic_str(component)
        )
    })
}

fn extract_relative_components(path: &Path) -> Result<Vec<String>, String> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(os_str) => {
                let part = os_str.to_str().ok_or_else(|| {
                    format!(
                        "migration path '{}' must be valid UTF-8",
                        format_diagnostic_path(path)
                    )
                })?;
                validate_path_component(part)?;
                parts.push(part.to_owned());
            }
            _ => {
                return Err(format!(
                    "migration path '{}' must only contain normal relative components",
                    format_diagnostic_path(path)
                ));
            }
        }
    }
    Ok(parts)
}

fn migration_module_file_name(
    root: &Path,
    migration_dir: &Path,
) -> Result<(String, String), String> {
    let rel = migration_dir.strip_prefix(root).map_err(|_| {
        format!(
            "migration directory '{}' is not below '{}'",
            format_diagnostic_path(migration_dir),
            format_diagnostic_path(root)
        )
    })?;
    let parts = extract_relative_components(rel)?;
    let Some((last, parent_parts)) = parts.split_last() else {
        return Err(format!(
            "migration directory '{}' must have a module path",
            format_diagnostic_path(migration_dir)
        ));
    };
    if last != "migrations" {
        return Err(format!(
            "migration directory '{}' must end with 'migrations'",
            format_diagnostic_path(migration_dir)
        ));
    }
    if parent_parts.is_empty() {
        return Err(format!(
            "migration directory '{}' must be nested under a module directory (e.g. 'src/<module>/migrations')",
            format_diagnostic_path(migration_dir)
        ));
    }

    for part in parent_parts {
        if !part
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        {
            return Err(format!(
                "migration module directory component '{}' in '{}' must use only ASCII letters, digits, '_', or '-'",
                format_diagnostic_str(part),
                format_diagnostic_path(migration_dir)
            ));
        }
    }

    let output_file_name = format!("migrations_{}.rs", parent_parts.join("_"));
    let canonical_dir = parts.join("/");
    Ok((output_file_name, canonical_dir))
}

fn parse_migration_entry(
    canonical_dir: &str,
    migration_dir: &Path,
    file_path: &Path,
) -> Result<PlannedMigration, String> {
    let rel_in_migrations = file_path.strip_prefix(migration_dir).map_err(|_| {
        format!(
            "migration file '{}' is not below '{}'",
            format_diagnostic_path(file_path),
            format_diagnostic_path(migration_dir)
        )
    })?;
    let rel_parts = extract_relative_components(rel_in_migrations)?;
    let (prefix, name) = match rel_parts.as_slice() {
        [name] => (String::new(), name.clone()),
        [backend, name] => {
            if !SUPPORTED_BACKENDS.contains(&backend.as_str()) {
                return Err(format!(
                    "unsupported migration backend '{}' in '{}': expected one of {}",
                    format_diagnostic_str(backend),
                    format_diagnostic_path(rel_in_migrations),
                    SUPPORTED_BACKENDS.join(", ")
                ));
            }
            (backend.clone(), name.clone())
        }
        _ => {
            return Err(format!(
                "unsupported migration path depth '{}' under '{}': expected '<file>' (shared) or '<backend>/<file>' (backend-specific)",
                format_diagnostic_path(rel_in_migrations),
                format_diagnostic_path(migration_dir)
            ));
        }
    };

    let relative_to_out_dir = format!("{canonical_dir}/{}", rel_parts.join("/"));
    let relative_path: PathBuf = canonical_dir
        .split('/')
        .chain(rel_parts.iter().map(String::as_str))
        .collect();

    Ok(PlannedMigration {
        source_path: file_path.to_path_buf(),
        relative_path,
        relative_to_out_dir,
        prefix,
        name,
    })
}

fn migration_sort_key(entry: &PlannedMigration) -> (&str, bool, u64, &str) {
    let numeric_prefix = entry
        .name
        .split('_')
        .next()
        .and_then(|prefix| prefix.parse::<u64>().ok());
    (
        entry.prefix.as_str(),
        numeric_prefix.is_none(),
        numeric_prefix.unwrap_or(0),
        entry.name.as_str(),
    )
}

fn validate_unique_migration_identities(
    migration_dir: &Path,
    entries: &[PlannedMigration],
) -> Result<(), String> {
    let mut seen: BTreeMap<(&str, &str), &PlannedMigration> = BTreeMap::new();

    for entry in entries {
        let prefix = entry.prefix.as_str();
        let backends: &[&str] = if prefix.is_empty() {
            SUPPORTED_BACKENDS
        } else {
            std::slice::from_ref(&prefix)
        };
        for &backend in backends {
            if let Some(existing) = seen.insert((backend, entry.name.as_str()), entry) {
                return Err(format!(
                    "duplicate migration identity '{}' for backend '{}' in '{}': '{}' conflicts with '{}'",
                    entry.name,
                    backend,
                    format_diagnostic_path(migration_dir),
                    existing.relative_to_out_dir,
                    entry.relative_to_out_dir
                ));
            }
        }
    }

    Ok(())
}

pub(crate) fn plan_migration_modules(
    root: &Path,
    migration_dirs: &[(PathBuf, Vec<PathBuf>)],
) -> Result<Vec<PlannedMigrationModule>, String> {
    let mut sorted_dirs: Vec<(&PathBuf, &Vec<PathBuf>)> = migration_dirs
        .iter()
        .map(|(dir, files)| (dir, files))
        .collect();
    sorted_dirs.sort_by_key(|(dir_a, _)| *dir_a);

    let mut seen_outputs: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut modules = Vec::with_capacity(sorted_dirs.len());

    for (migration_dir, files) in sorted_dirs {
        let (output_file_name, canonical_dir) = migration_module_file_name(root, migration_dir)?;
        let normalized_output = output_file_name.to_ascii_lowercase();
        if let Some((existing_output, existing_dir)) = seen_outputs.insert(
            normalized_output,
            (output_file_name.clone(), canonical_dir.clone()),
        ) {
            return if existing_output == output_file_name {
                Err(format!(
                    "migration module destination collision for '{output_file_name}': '{existing_dir}' and '{canonical_dir}'"
                ))
            } else {
                Err(format!(
                    "case-insensitive migration module destination collision between '{existing_output}' and '{output_file_name}': '{existing_dir}' and '{canonical_dir}'"
                ))
            };
        }

        let mut entries = Vec::with_capacity(files.len());
        for file_path in files {
            entries.push(parse_migration_entry(
                &canonical_dir,
                migration_dir,
                file_path,
            )?);
        }

        entries.sort_by(|a, b| migration_sort_key(a).cmp(&migration_sort_key(b)));
        validate_unique_migration_identities(migration_dir, &entries)?;

        modules.push(PlannedMigrationModule {
            output_file_name,
            entries,
        });
    }

    Ok(modules)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_normal_migration_paths() {
        assert_eq!(
            validate_migration_path("wallet/migrations/001_initialize.sql"),
            Ok(())
        );
    }

    #[test]
    fn rejects_source_and_output_injection_characters() {
        let root = Path::new("src");
        for path in [
            "wallet/migrations/001_newline\n.sql",
            "wallet/migrations/001_carriage\rreturn.sql",
            "wallet/migrations/001_escape\u{1b}.sql",
            "wallet/migrations/001_bell\u{07}.sql",
            "wallet/migrations/001_\"#], malicious.sql",
            "wallet/migrations/001_bidi\u{202e}.sql",
            "wallet/migrations/001_bidi_isolate\u{2066}.sql",
        ] {
            assert_eq!(
                validate_migration_path(path),
                Err(INVALID_PATH_CHARACTER),
                "path should be rejected: {path:?}"
            );

            let err = plan_migration_modules(
                root,
                &[(
                    PathBuf::from("src/wallet/migrations"),
                    vec![root.join(path)],
                )],
            )
            .expect_err("planner must reject path with invalid characters");
            assert!(
                !err.chars().any(|ch| ch.is_control() || is_bidi_control(ch)),
                "planner error must escape control and bidi characters: {err:?}"
            );
        }

        // Backslash rejection on raw migration path strings is platform-independent;
        // planner-level literal-backslash rejection is Unix-only because '\' is a
        // path separator on Windows.
        assert_eq!(
            validate_migration_path("wallet/migrations/sqlite\\7_example.sql"),
            Err(INVALID_PATH_CHARACTER)
        );
    }

    #[test]
    fn rejects_unsupported_backend_directories() {
        let root = Path::new("src");
        let err = plan_migration_modules(
            root,
            &[(
                PathBuf::from("src/wallet/migrations"),
                vec![PathBuf::from("src/wallet/migrations/sqltie/7_example.sql")],
            )],
        )
        .expect_err("misspelled backend directory must be rejected");
        assert!(err.contains("unsupported migration backend"), "{err}");
        assert!(err.contains("sqltie"), "{err}");
        assert!(err.contains("sqlite"), "{err}");
        assert!(err.contains("postgres"), "{err}");
    }

    #[test]
    fn source_literals_are_escaped_defensively() {
        assert_eq!(rust_string_literal("a\"b\n.sql"), "\"a\\\"b\\n.sql\"");
    }

    #[test]
    fn preserves_existing_module_names_and_disjoint_backend_identities() {
        let root = Path::new("src");
        let planned = plan_migration_modules(
            root,
            &[
                (
                    PathBuf::from("src/mint/migrations"),
                    vec![
                        PathBuf::from("src/mint/migrations/sqlite/20250901090000_add_kv_store.sql"),
                        PathBuf::from(
                            "src/mint/migrations/postgres/20250901090000_add_kv_store.sql",
                        ),
                    ],
                ),
                (
                    PathBuf::from("src/mint/auth/migrations"),
                    vec![
                        PathBuf::from("src/mint/auth/migrations/sqlite/1_initial.sql"),
                        PathBuf::from("src/mint/auth/migrations/postgres/1_initial.sql"),
                    ],
                ),
                (
                    PathBuf::from("src/wallet/migrations"),
                    vec![
                        PathBuf::from("src/wallet/migrations/0_shared.sql"),
                        PathBuf::from("src/wallet/migrations/sqlite/1_sqlite_only.sql"),
                        PathBuf::from("src/wallet/migrations/postgres/1_sqlite_only.sql"),
                    ],
                ),
            ],
        )
        .expect("valid layouts should succeed");

        let names: Vec<&str> = planned
            .iter()
            .map(|module| module.output_file_name.as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                "migrations_mint_auth.rs",
                "migrations_mint.rs",
                "migrations_wallet.rs",
            ]
        );

        let wallet_entries: Vec<(&str, &str, &str)> = planned[2]
            .entries
            .iter()
            .map(|e| {
                (
                    e.prefix.as_str(),
                    e.name.as_str(),
                    e.relative_to_out_dir.as_str(),
                )
            })
            .collect();
        assert_eq!(
            wallet_entries,
            vec![
                ("", "0_shared.sql", "wallet/migrations/0_shared.sql"),
                (
                    "postgres",
                    "1_sqlite_only.sql",
                    "wallet/migrations/postgres/1_sqlite_only.sql",
                ),
                (
                    "sqlite",
                    "1_sqlite_only.sql",
                    "wallet/migrations/sqlite/1_sqlite_only.sql",
                ),
            ]
        );
    }

    #[test]
    fn sorts_mixed_depths_numeric_prefixes_and_ties_deterministically() {
        let root = Path::new("src");
        let planned = plan_migration_modules(
            root,
            &[(
                PathBuf::from("src/wallet/migrations"),
                vec![
                    PathBuf::from("src/wallet/migrations/sqlite/10_ten.sql"),
                    PathBuf::from("src/wallet/migrations/sqlite/0_init.sql"),
                    PathBuf::from("src/wallet/migrations/2_shared.sql"),
                    PathBuf::from("src/wallet/migrations/0_shared_init.sql"),
                    PathBuf::from("src/wallet/migrations/sqlite/20260810000000_drop.sql"),
                    PathBuf::from("src/wallet/migrations/sqlite/20260810000000_derivation.sql"),
                    PathBuf::from("src/wallet/migrations/sqlite/2_two.sql"),
                    PathBuf::from("src/wallet/migrations/sqlite/non_numeric_sqlite.sql"),
                    PathBuf::from("src/wallet/migrations/postgres/1_pg.sql"),
                    PathBuf::from("src/wallet/migrations/non_numeric.sql"),
                ],
            )],
        )
        .expect("mixed-depth sort should succeed");

        let ordered: Vec<(&str, &str)> = planned[0]
            .entries
            .iter()
            .map(|e| (e.prefix.as_str(), e.name.as_str()))
            .collect();
        assert_eq!(
            ordered,
            vec![
                ("", "0_shared_init.sql"),
                ("", "2_shared.sql"),
                ("", "non_numeric.sql"),
                ("postgres", "1_pg.sql"),
                ("sqlite", "0_init.sql"),
                ("sqlite", "2_two.sql"),
                ("sqlite", "10_ten.sql"),
                ("sqlite", "20260810000000_derivation.sql"),
                ("sqlite", "20260810000000_drop.sql"),
                ("sqlite", "non_numeric_sqlite.sql"),
            ]
        );
    }

    fn plan_dirs(dirs: &[(&str, &[&str])]) -> Result<Vec<PlannedMigrationModule>, String> {
        let inputs: Vec<(PathBuf, Vec<PathBuf>)> = dirs
            .iter()
            .map(|(dir, files)| {
                (
                    PathBuf::from(dir),
                    files.iter().map(PathBuf::from).collect(),
                )
            })
            .collect();
        plan_migration_modules(Path::new("src"), &inputs)
    }

    #[test]
    fn rejects_duplicate_generated_module_destinations() {
        let err = plan_dirs(&[
            (
                "src/demo/nested/migrations",
                &["src/demo/nested/migrations/1_a.sql"],
            ),
            (
                "src/demo_nested/migrations",
                &["src/demo_nested/migrations/2_b.sql"],
            ),
        ])
        .expect_err("colliding generated module filenames must be rejected");

        assert!(err.contains("migrations_demo_nested.rs"), "{err}");
        assert!(err.contains("demo/nested/migrations"), "{err}");
        assert!(err.contains("demo_nested/migrations"), "{err}");

        // Case-insensitive destination collision (e.g. macOS APFS / Windows NTFS)
        let ci_err = plan_dirs(&[
            (
                "src/mint/auth/migrations",
                &["src/mint/auth/migrations/1_a.sql"],
            ),
            (
                "src/mint_Auth/migrations",
                &["src/mint_Auth/migrations/2_b.sql"],
            ),
        ])
        .expect_err("case-insensitive colliding generated module filenames must be rejected");

        assert!(ci_err.contains("migrations_mint_auth.rs"), "{ci_err}");
        assert!(ci_err.contains("migrations_mint_Auth.rs"), "{ci_err}");
        assert!(ci_err.contains("mint/auth/migrations"), "{ci_err}");
        assert!(ci_err.contains("mint_Auth/migrations"), "{ci_err}");

        // Non-ASCII module directory components (e.g. Unicode NFC vs NFD equivalents on APFS)
        for (dir, file) in [
            (
                "src/caf\u{e9}/auth/migrations",
                "src/caf\u{e9}/auth/migrations/1_a.sql",
            ),
            (
                "src/cafe\u{301}_auth/migrations",
                "src/cafe\u{301}_auth/migrations/1_a.sql",
            ),
        ] {
            let unicode_err = plan_dirs(&[(dir, &[file])])
                .expect_err("non-ASCII module directory component must be rejected");
            assert!(unicode_err.contains("ASCII"), "{unicode_err}");
        }
    }

    #[test]
    fn rejects_unsupported_migration_directory_depths() {
        let deep_err = plan_dirs(&[(
            "src/wallet/migrations",
            &["src/wallet/migrations/sqlite/nested/7_example.sql"],
        )])
        .expect_err("depth-3 migration path must be rejected");
        assert!(
            deep_err.contains("unsupported migration path depth"),
            "{deep_err}"
        );

        let root_migrations_err = plan_dirs(&[("src/migrations", &["src/migrations/1_root.sql"])])
            .expect_err("migrations directly under src must be rejected");
        assert!(
            root_migrations_err.contains("nested under a module directory"),
            "{root_migrations_err}"
        );
    }

    #[test]
    fn rejects_duplicate_applicable_migration_identities() {
        for files in [
            &[
                "src/wallet/migrations/7_example.sql",
                "src/wallet/migrations/sqlite/7_example.sql",
            ][..],
            &[
                "src/wallet/migrations/sqlite/7_example.sql",
                "src/wallet/migrations/7_example.sql",
            ][..],
            &[
                "src/wallet/migrations/sqlite/7_example.sql",
                "src/wallet/migrations/sqlite/7_example.sql",
            ][..],
            &[
                "src/wallet/migrations/7_example.sql",
                "src/wallet/migrations/7_example.sql",
            ][..],
        ] {
            let err = plan_dirs(&[("src/wallet/migrations", files)])
                .expect_err("duplicate applicable migration identity must be rejected");
            assert!(err.contains("7_example.sql"), "{err}");
            assert!(err.contains("sqlite"), "{err}");
        }
    }

    #[test]
    fn rejects_non_normal_path_components() {
        let err = plan_dirs(&[(
            "src/wallet/migrations",
            &["src/wallet/migrations/../7_example.sql"],
        )])
        .expect_err("parent dir component must be rejected");
        assert!(err.contains("normal relative components"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn rejects_literal_backslash_in_unix_migration_filenames() {
        let file_err = plan_dirs(&[(
            "src/wallet/migrations",
            &["src/wallet/migrations/7_demo\\part.sql"],
        )])
        .expect_err("literal backslash in filename must be rejected on Unix");
        assert!(file_err.contains("backslash"), "{file_err}");

        let dir_err = plan_dirs(&[(
            "src/mint\\auth/migrations",
            &["src/mint\\auth/migrations/sqlite/1_init.sql"],
        )])
        .expect_err("literal backslash in directory name must be rejected on Unix");
        assert!(dir_err.contains("backslash"), "{dir_err}");
    }
}
