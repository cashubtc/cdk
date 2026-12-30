//! Stataments mod
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, RwLock};

use cdk_common::database::Error;

use crate::database::DatabaseExecutor;
use crate::value::Value;

/// The Column type
pub type Column = Value;

/// Expected response type for a given SQL statement
#[derive(Debug, Clone, Copy, Default)]
pub enum ExpectedSqlResponse {
    /// A single row
    SingleRow,
    /// All the rows that matches a query
    #[default]
    ManyRows,
    /// How many rows were affected by the query
    AffectedRows,
    /// Return the first column of the first row
    Pluck,
    /// Batch
    Batch,
}

/// Part value
#[derive(Debug, Clone)]
pub enum PlaceholderValue {
    /// Value
    Value(Value),
    /// Set
    Set(Vec<Value>),
}

impl From<Value> for PlaceholderValue {
    fn from(value: Value) -> Self {
        PlaceholderValue::Value(value)
    }
}

impl From<Vec<Value>> for PlaceholderValue {
    fn from(value: Vec<Value>) -> Self {
        PlaceholderValue::Set(value)
    }
}

/// SQL Part
#[derive(Debug, Clone)]
pub enum SqlPart {
    /// Raw SQL statement
    Raw(Arc<str>),
    /// Placeholder
    Placeholder(Arc<str>, Option<PlaceholderValue>),
}

/// SQL parser error
#[derive(Debug, PartialEq, thiserror::Error)]
pub enum SqlParseError {
    /// Invalid SQL
    #[error("Unterminated String literal")]
    UnterminatedStringLiteral,
    /// Invalid placeholder name
    #[error("Invalid placeholder name")]
    InvalidPlaceholder,
}

/// Rudimentary SQL parser.
///
/// This function does not validate the SQL statement, it only extracts the placeholder to be
/// database agnostic.
pub fn split_sql_parts(input: &str) -> Result<Vec<SqlPart>, SqlParseError> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut chars = input.chars().peekable();

    while let Some(&c) = chars.peek() {
        match c {
            '\'' | '"' => {
                // Start of string literal
                let quote = c;
                current.push(
                    chars
                        .next()
                        .ok_or(SqlParseError::UnterminatedStringLiteral)?,
                );

                let mut closed = false;
                while let Some(&next) = chars.peek() {
                    current.push(
                        chars
                            .next()
                            .ok_or(SqlParseError::UnterminatedStringLiteral)?,
                    );

                    if next == quote {
                        if chars.peek() == Some(&quote) {
                            // Escaped quote (e.g. '' inside strings)
                            current.push(
                                chars
                                    .next()
                                    .ok_or(SqlParseError::UnterminatedStringLiteral)?,
                            );
                        } else {
                            closed = true;
                            break;
                        }
                    }
                }

                if !closed {
                    return Err(SqlParseError::UnterminatedStringLiteral);
                }
            }

            '-' => {
                current.push(
                    chars
                        .next()
                        .ok_or(SqlParseError::UnterminatedStringLiteral)?,
                );

                if chars.peek() == Some(&'-') {
                    while let Some(&next) = chars.peek() {
                        current.push(
                            chars
                                .next()
                                .ok_or(SqlParseError::UnterminatedStringLiteral)?,
                        );
                        if next == '\n' {
                            break;
                        }
                    }
                }
            }

            ':' => {
                chars.next(); // consume ':'

                if chars.peek() == Some(&':') {
                    current.push(':');
                    current.push(
                        chars
                            .next()
                            .ok_or(SqlParseError::UnterminatedStringLiteral)?,
                    );
                    continue;
                }

                // Flush current raw SQL
                if !current.is_empty() {
                    parts.push(SqlPart::Raw(current.clone().into()));
                    current.clear();
                }

                let mut name = String::new();

                while let Some(&next) = chars.peek() {
                    if next.is_alphanumeric() || next == '_' {
                        name.push(
                            chars
                                .next()
                                .ok_or(SqlParseError::UnterminatedStringLiteral)?,
                        );
                    } else {
                        break;
                    }
                }

                if name.is_empty() {
                    return Err(SqlParseError::InvalidPlaceholder);
                }

                parts.push(SqlPart::Placeholder(name.into(), None));
            }

            _ => {
                current.push(
                    chars
                        .next()
                        .ok_or(SqlParseError::UnterminatedStringLiteral)?,
                );
            }
        }
    }

    if !current.is_empty() {
        parts.push(SqlPart::Raw(current.into()));
    }

    Ok(parts)
}

type Cache = HashMap<String, (Vec<SqlPart>, Option<Arc<str>>)>;

/// Upper bound on cached parsed SQL templates in the process-wide `query()` cache.
///
/// The static mint and wallet queries plus bounded batch templates total well under
/// 600 distinct strings, so 1024 gives headroom for both in a single process while
/// preventing unbounded memory growth if dynamically generated SQL is passed to `query()`.
const MAX_STATEMENT_CACHE_ENTRIES: usize = 1024;

static CACHE_FULL_WARNED: AtomicBool = AtomicBool::new(false);

/// Sql message
#[derive(Debug, Clone, Default)]
pub struct Statement {
    cache: Arc<RwLock<Cache>>,
    cached_sql: Option<Arc<str>>,
    sql: Option<String>,
    positional: Option<(String, Vec<Value>)>,
    /// The SQL statement
    pub parts: Vec<SqlPart>,
    /// The expected response type
    pub expected_response: ExpectedSqlResponse,
}

impl Statement {
    /// Creates a statement from pre-numbered positional SQL and bound values.
    ///
    /// The SQL must already use `$1..$n` placeholders in order and `values` must
    /// match them one-to-one. The statement is neither parsed nor cached, and
    /// subsequent named [`bind`](Self::bind) or [`bind_vec`](Self::bind_vec)
    /// calls have no effect.
    #[inline]
    pub fn from_positional(sql: String, values: Vec<Value>) -> Self {
        Self {
            positional: Some((sql, values)),
            ..Default::default()
        }
    }

    /// Creates a new statement
    fn new(sql: &str, cache: Arc<RwLock<Cache>>) -> Result<Self, SqlParseError> {
        let parsed = cache
            .read()
            .map(|cache| cache.get(sql).cloned())
            .ok()
            .flatten();

        if let Some((parts, cached_sql)) = parsed {
            Ok(Self {
                parts,
                cached_sql,
                sql: None,
                positional: None,
                cache,
                ..Default::default()
            })
        } else {
            let parts = split_sql_parts(sql)?;

            let inserted = if let Ok(mut cache) = cache.write() {
                if cache.len() < MAX_STATEMENT_CACHE_ENTRIES {
                    cache.insert(sql.to_owned(), (parts.clone(), None));
                    true
                } else {
                    if !CACHE_FULL_WARNED.swap(true, Ordering::Relaxed) {
                        tracing::warn!(
                            max_entries = MAX_STATEMENT_CACHE_ENTRIES,
                            "SQL statement cache reached capacity; new statements will be parsed on each call"
                        );
                    }
                    false
                }
            } else {
                tracing::warn!("Failed to acquire write lock for SQL statement cache");
                false
            };

            Ok(Self {
                parts,
                sql: if inserted { Some(sql.to_owned()) } else { None },
                positional: None,
                cache,
                ..Default::default()
            })
        }
    }

    /// A `Set` placeholder expands to one `$n` slot per element, and positional SQL is built per
    /// call, so in both cases the rendered SQL differs from call to call and cannot key a
    /// prepared-statement cache.
    pub fn is_cacheable(&self) -> bool {
        self.positional.is_none()
            && !self.parts.iter().any(|part| {
                matches!(
                    part,
                    SqlPart::Placeholder(_, Some(PlaceholderValue::Set(_)))
                )
            })
    }

    /// Convert Statement into a SQL statement and the list of placeholders
    ///
    /// By default it converts the statement into placeholder using $1..$n placeholders which seems
    /// to be more widely supported, although it can be reimplemented with other formats since part
    /// is public
    pub fn to_sql(self) -> Result<(String, Vec<Value>), Error> {
        if let Some(positional) = self.positional {
            return Ok(positional);
        }

        let has_set_placeholder = !self.is_cacheable();

        if let (false, Some(cached_sql)) = (has_set_placeholder, self.cached_sql) {
            let sql = cached_sql.to_string();
            let mut values = Vec::with_capacity(self.parts.len() / 2 + 1);
            for part in self.parts {
                if let SqlPart::Placeholder(name, value) = part {
                    match value.ok_or_else(|| Error::MissingPlaceholder(name.to_string()))? {
                        PlaceholderValue::Value(value) => values.push(value),
                        PlaceholderValue::Set(set) => values.extend(set),
                    }
                }
            }
            return Ok((sql, values));
        }

        let mut placeholder_values = Vec::with_capacity(self.parts.len());
        let mut can_be_cached = true;
        let mut sql = String::with_capacity(self.parts.len() * 16);
        let mut first = true;

        for part in self.parts {
            if !first {
                sql.push(' ');
            }
            first = false;
            match part {
                SqlPart::Placeholder(name, value) => {
                    match value.ok_or_else(|| Error::MissingPlaceholder(name.to_string()))? {
                        PlaceholderValue::Value(value) => {
                            placeholder_values.push(value);
                            let _ = write!(sql, "${}", placeholder_values.len());
                        }
                        PlaceholderValue::Set(mut values) => {
                            can_be_cached = false;
                            let start_size = placeholder_values.len();
                            placeholder_values.append(&mut values);
                            for idx in (start_size + 1)..=placeholder_values.len() {
                                if idx > start_size + 1 {
                                    sql.push_str(", ");
                                }
                                let _ = write!(sql, "${idx}");
                            }
                        }
                    }
                }
                SqlPart::Raw(raw) => {
                    sql.push_str(raw.trim());
                }
            }
        }

        if can_be_cached {
            if let Some(original_sql) = self.sql {
                let _ = self.cache.write().map(|mut cache| {
                    if let Some((_, cached_sql)) = cache.get_mut(&original_sql) {
                        *cached_sql = Some(sql.clone().into());
                    }
                });
            }
        }

        Ok((sql, placeholder_values))
    }

    fn bind_placeholder(&mut self, name: &str, value: PlaceholderValue) {
        let mut value = Some(value);
        let mut first_slot: Option<usize> = None;

        for idx in 0..self.parts.len() {
            let matches = matches!(
                &self.parts[idx],
                SqlPart::Placeholder(part_name, _) if **part_name == *name
            );
            if matches {
                let bound = match value.take() {
                    Some(v) => {
                        first_slot = Some(idx);
                        Some(v)
                    }
                    None => first_slot.and_then(|first_idx| match &self.parts[first_idx] {
                        SqlPart::Placeholder(_, Some(v)) => Some(v.clone()),
                        _ => None,
                    }),
                };
                if let (Some(bound), SqlPart::Placeholder(_, part_value)) =
                    (bound, &mut self.parts[idx])
                {
                    *part_value = Some(bound);
                }
            }
        }
    }

    /// Binds a given placeholder to a value.
    #[inline]
    pub fn bind<C, V>(mut self, name: C, value: V) -> Self
    where
        C: ToString,
        V: Into<Value>,
    {
        let name = name.to_string();
        self.bind_placeholder(&name, value.into().into());
        self
    }

    /// Binds a single variable with a vector.
    ///
    /// This will rewrite the function from `:foo` (where value is vec![1, 2, 3]) to `:foo0, :foo1,
    /// :foo2` and binds each value from the value vector accordingly.
    ///
    /// Returns an error if the vector is empty, as empty `IN` clauses produce invalid SQL.
    ///
    /// A one-element vector binds as a scalar, because it renders the same SQL as `bind` and a
    /// `Set` placeholder would make `is_cacheable` false and cost the prepared statement.
    #[inline]
    pub fn bind_vec<C, V>(mut self, name: C, value: Vec<V>) -> Result<Self, Error>
    where
        C: ToString,
        V: Into<Value>,
    {
        let name = name.to_string();

        if value.is_empty() {
            return Err(Error::EmptyInClause(name));
        }

        let mut values: Vec<Value> = value.into_iter().map(|x| x.into()).collect();

        let placeholder = if values.len() == 1 {
            PlaceholderValue::Value(values.swap_remove(0))
        } else {
            PlaceholderValue::Set(values)
        };
        self.bind_placeholder(&name, placeholder);

        Ok(self)
    }

    /// Executes a query and returns the affected rows
    pub async fn pluck<C>(self, conn: &C) -> Result<Option<Value>, Error>
    where
        C: DatabaseExecutor,
    {
        conn.pluck(self).await
    }

    /// Executes a query and returns the affected rows
    pub async fn batch<C>(self, conn: &C) -> Result<(), Error>
    where
        C: DatabaseExecutor,
    {
        conn.batch(self).await
    }

    /// Executes a query and returns the affected rows
    pub async fn execute<C>(self, conn: &C) -> Result<usize, Error>
    where
        C: DatabaseExecutor,
    {
        conn.execute(self).await
    }

    /// Runs the query and returns the first row or None
    pub async fn fetch_one<C>(self, conn: &C) -> Result<Option<Vec<Column>>, Error>
    where
        C: DatabaseExecutor,
    {
        conn.fetch_one(self).await
    }

    /// Runs the query and returns the first row or None
    pub async fn fetch_all<C>(self, conn: &C) -> Result<Vec<Vec<Column>>, Error>
    where
        C: DatabaseExecutor,
    {
        conn.fetch_all(self).await
    }
}

/// Creates a new query statement
#[inline(always)]
pub fn query(sql: &str) -> Result<Statement, Error> {
    static CACHE: LazyLock<Arc<RwLock<Cache>>> =
        LazyLock::new(|| Arc::new(RwLock::new(HashMap::new())));
    Statement::new(sql, CACHE.clone()).map_err(|e| Error::Database(Box::new(e)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_vec_errors_on_empty_vec() {
        let stmt = query("SELECT * FROM foo WHERE id IN (:ids)").unwrap();
        let result = stmt.bind_vec("ids", Vec::<Vec<u8>>::new());
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), Error::EmptyInClause(name) if name == "ids"));
    }

    #[test]
    fn parser_preserves_postgres_cast_operator() {
        let stmt = query("SELECT (ord - 1)::int AS matched WHERE id = :id")
            .unwrap()
            .bind("id", "quote-id");

        let (sql, values) = stmt.to_sql().unwrap();

        assert_eq!(sql, "SELECT (ord - 1)::int AS matched WHERE id = $1");
        assert_eq!(values.len(), 1);
    }

    #[test]
    fn is_cacheable_only_for_fixed_arity_statements() {
        let fixed = query("SELECT * FROM proof WHERE y = :y")
            .unwrap()
            .bind("y", vec![1u8]);
        assert!(fixed.is_cacheable());

        let variable = query("SELECT * FROM proof WHERE y IN (:ys)")
            .unwrap()
            .bind_vec("ys", vec![vec![1u8], vec![2u8]])
            .unwrap();
        assert!(!variable.is_cacheable());

        let positional = Statement::from_positional(
            "SELECT * FROM proof WHERE y = $1".to_owned(),
            vec![Value::from(vec![1u8])],
        );
        assert!(!positional.is_cacheable());
    }

    #[test]
    fn is_cacheable_tracks_the_sql_to_sql_can_memoize() {
        let raw_sql = "SELECT * FROM is_cacheable_agreement WHERE id IN (:ids)";

        let single = query(raw_sql).unwrap().bind("ids", 1_i64);
        assert!(single.is_cacheable());
        let (sql, _) = single.to_sql().unwrap();
        assert_eq!(
            sql,
            "SELECT * FROM is_cacheable_agreement WHERE id IN ( $1 )"
        );

        let many = query(raw_sql)
            .unwrap()
            .bind_vec("ids", vec![1_i64, 2])
            .unwrap();
        assert!(!many.is_cacheable());
        let (sql, _) = many.to_sql().unwrap();
        assert_eq!(
            sql,
            "SELECT * FROM is_cacheable_agreement WHERE id IN ( $1, $2 )"
        );
    }

    #[test]
    fn one_element_bind_vec_matches_a_scalar_bind() {
        let raw_sql = "SELECT * FROM single_bind_vec WHERE id IN (:ids)";

        let single = query(raw_sql)
            .unwrap()
            .bind_vec("ids", vec![1_i64])
            .unwrap();
        assert!(single.is_cacheable());
        let (vec_sql, vec_values) = single.to_sql().unwrap();

        let (scalar_sql, scalar_values) =
            query(raw_sql).unwrap().bind("ids", 1_i64).to_sql().unwrap();

        assert_eq!(vec_sql, scalar_sql);
        assert_eq!(vec_values, scalar_values);
    }

    #[test]
    fn bind_vec_ignores_cached_sql_for_same_query_string() {
        let raw_sql = "SELECT * FROM cached_sql_vec_bug WHERE id IN (:ids)";

        let (cached_sql, cached_values) =
            query(raw_sql).unwrap().bind("ids", 1_i64).to_sql().unwrap();
        assert!(cached_sql.contains("$1"));
        assert_eq!(cached_values.len(), 1);

        let (sql, values) = query(raw_sql)
            .unwrap()
            .bind_vec("ids", vec![1_i64, 2, 3])
            .unwrap()
            .to_sql()
            .unwrap();

        assert!(sql.contains("$1, $2, $3"));
        assert_eq!(values.len(), 3);
    }

    #[test]
    fn from_positional_returns_sql_and_values_verbatim() {
        let raw_sql = "INSERT INTO items (a, b) VALUES ($1, $2) -- :ignored".to_owned();
        let expected_values = vec![Value::from(42_i64), Value::from("hello")];

        let (sql, values) = Statement::from_positional(raw_sql.clone(), expected_values.clone())
            .bind("ignored", "should_not_apply")
            .to_sql()
            .unwrap();

        assert_eq!(sql, raw_sql);
        assert_eq!(values, expected_values);
    }

    #[test]
    fn bind_placeholder_handles_single_and_repeated_placeholders() {
        let (sql, values) = query("SELECT * FROM t WHERE a = :x")
            .unwrap()
            .bind("x", 7_i64)
            .to_sql()
            .unwrap();
        assert_eq!(sql, "SELECT * FROM t WHERE a = $1");
        assert_eq!(values, vec![Value::Integer(7)]);

        let (sql, values) = query("SELECT * FROM t WHERE a = :x OR b = :x")
            .unwrap()
            .bind("x", "dup")
            .to_sql()
            .unwrap();
        assert_eq!(sql, "SELECT * FROM t WHERE a = $1 OR b = $2");
        assert_eq!(
            values,
            vec![Value::Text("dup".to_owned()), Value::Text("dup".to_owned())]
        );

        let (sql, values) = query("SELECT * FROM t WHERE a IN (:xs) OR b IN (:xs)")
            .unwrap()
            .bind_vec("xs", vec![1_i64, 2])
            .unwrap()
            .to_sql()
            .unwrap();
        assert_eq!(
            sql,
            "SELECT * FROM t WHERE a IN ( $1, $2 ) OR b IN ( $3, $4 )"
        );
        assert_eq!(
            values,
            vec![
                Value::Integer(1),
                Value::Integer(2),
                Value::Integer(1),
                Value::Integer(2),
            ]
        );
    }

    #[test]
    fn statement_cache_caps_at_max_entries() {
        let cache: Arc<RwLock<Cache>> = Arc::new(RwLock::new(HashMap::new()));

        for idx in 0..(MAX_STATEMENT_CACHE_ENTRIES + 5) {
            let raw_sql = format!("SELECT * FROM cap_test_{idx} WHERE id = :id");
            let (sql, values) = Statement::new(&raw_sql, cache.clone())
                .unwrap()
                .bind("id", idx as i64)
                .to_sql()
                .unwrap();

            assert_eq!(sql, format!("SELECT * FROM cap_test_{idx} WHERE id = $1"));
            assert_eq!(values, vec![Value::Integer(idx as i64)]);
        }

        assert_eq!(cache.read().unwrap().len(), MAX_STATEMENT_CACHE_ENTRIES);
    }
}
