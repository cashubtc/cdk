{
  description = "CDK Flake";

  nixConfig = {
    fallback = true;
    extra-substituters = [
      "https://cache.cashudevkit.org"
      "https://cashudevkit.cachix.org"
    ];
    extra-trusted-public-keys = [
      "cashudevkit:Ukc9ltM4674fDHWWay+q4vdHDYKF48QIm6A+0z5/FqQ="
      "cashudevkit.cachix.org-1:zFKdvMiTllKWxIFNTjXgisZsOFufmaZXjWJNcmc8r+4="
    ];
  };

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
    nixpkgs-unstable.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs = {
        nixpkgs.follows = "nixpkgs";
      };
    };

    flake-utils.url = "github:numtide/flake-utils";

    dart-overlay = {
      url = "github:roman-vanesyan/dart-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    crane = {
      url = "github:ipetkov/crane";
    };
  };

  outputs =
    { self
    , nixpkgs
    , nixpkgs-unstable
    , rust-overlay
    , flake-utils
    , dart-overlay
    , crane
    , ...
    }@inputs:
    flake-utils.lib.eachSystem [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" ] (
      system:
      let
        # Architecture-specific configuration for static musl builds
        muslTarget =
          {
            "x86_64-linux" = "x86_64-unknown-linux-musl";
            "aarch64-linux" = "aarch64-unknown-linux-musl";
          }.${system} or null;

        archSuffix =
          {
            "x86_64-linux" = "x86_64";
            "aarch64-linux" = "aarch64";
            "x86_64-darwin" = "x86_64-apple-darwin";
            "aarch64-darwin" = "aarch64-apple-darwin";
          }.${system} or null;

        # Rust host target triple (used by binding derivations)
        hostTarget =
          {
            "x86_64-linux" = "x86_64-unknown-linux-gnu";
            "aarch64-linux" = "aarch64-unknown-linux-gnu";
            "x86_64-darwin" = "x86_64-apple-darwin";
            "aarch64-darwin" = "aarch64-apple-darwin";
          }.${system};

        cargoTargetEnvName =
          {
            "x86_64-linux" = "CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER";
            "aarch64-linux" = "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER";
          }.${system} or null;

        overlays = [ (import rust-overlay) ];

        # Derive version from Cargo.toml so there is a single source of truth
        version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;

        lib = pkgs.lib;
        stdenv = pkgs.stdenv;
        isDarwin = stdenv.isDarwin;
        libsDarwin = lib.optionals isDarwin [
          # Additional drwin specific inputs can be set here
          # Note: Security and SystemConfiguration frameworks are provided by the default SDK
        ];

        # Dependencies
        pkgs = import nixpkgs {
          inherit system overlays;
        };

        pkgsUnstable = import nixpkgs-unstable {
          inherit system;
        };

        # Dart SDK from dart-overlay
        dartpkgs = dart-overlay.packages.${system};

        # Static/musl packages for fully static binary builds (Linux only)
        pkgsMusl =
          if muslTarget != null then
            import nixpkgs
              {
                localSystem = system;
                crossSystem = {
                  config = muslTarget;
                  isStatic = true;
                };
              }
          else
            null;

        # Toolchains
        # latest stable
        stable_toolchain = pkgs.rust-bin.stable."1.100.1".default.override {
          targets = [
            "wasm32-unknown-unknown"
            "aarch64-apple-ios"
            "x86_64-apple-ios"
            "aarch64-apple-ios-sim"
            "aarch64-apple-darwin"
            "x86_64-apple-darwin"
          ];
          extensions = [
            "rustfmt"
            "clippy"
            "rust-analyzer"
            "llvm-tools-preview"
          ];
        };

        # MSRV stable
        msrv_toolchain = pkgs.rust-bin.stable."1.85.0".default.override {
          targets = [ "wasm32-unknown-unknown" ]; # wasm
          extensions = [
            "rustfmt"
            "clippy"
            "rust-analyzer"
            "llvm-tools-preview"
          ];
        };

        # Nightly used for formatting
        nightly_toolchain = pkgs.rust-bin.selectLatestNightlyWith (
          toolchain:
          toolchain.default.override {
            extensions = [
              "rustfmt"
              "clippy"
              "rust-analyzer"
              "rust-src"
              "llvm-tools-preview"
            ];
            targets = [ "wasm32-unknown-unknown" ]; # wasm
          }
        );

        # Stable toolchain with musl target for static builds (Linux only)
        static_toolchain =
          if muslTarget != null then
            pkgs.rust-bin.stable."1.100.1".default.override
              {
                targets = [ muslTarget ];
              }
          else
            null;

        # Shim for native_toolchain_rust (Dart package) which requires rustup.
        # Nix provides Rust directly, so this fakes the rustup commands.
        rustupShim = pkgs.writeShellScriptBin "rustup" ''
          case "''${1:-}" in
            show)
              version=$(rustc --version | sed 's/rustc //')
              echo "''${version} (nix)"
              ;;
            run)
              shift  # drop "run"
              shift  # drop channel
              exec "$@"
              ;;
            target)
              # no-op: Nix provides targets via stable_toolchain
              ;;
            *)
              echo "rustup shim: unsupported command '$*'" >&2
              exit 1
              ;;
          esac
        '';

        # ========================================
        # Crane setup for cached builds
        # ========================================
        # Keep usage lints enabled for real sources, but disable checks whose
        # inputs Crane intentionally removes from dependency-cache sources.
        craneLibBase = (crane.mkLib pkgs).overrideScope (_final: prev: {
          mkDummySrc = prev.mkDummySrc.override {
            cleanCargoToml = import ./nix/crane-dummy-manifest.nix prev.cleanCargoToml;
          };
        });
        craneLib = craneLibBase.overrideToolchain stable_toolchain;
        # Cargo 1.85 predates these lints and warns about [lints.cargo] itself.
        craneLibMsrv = (crane.mkLib pkgs).overrideToolchain msrv_toolchain;
        craneLibStatic =
          if static_toolchain != null then craneLibBase.overrideToolchain static_toolchain else null;

        # Source for crane builds - uses lib.fileset for efficient filtering.
        # Only Rust workspace inputs and UniFFI configs are included so edits to
        # non-Rust files (.typos.toml, rustfmt.toml, fuzz/, binding host tests,
        # or integration test suites) do not bust Attic check caches.
        bindingsRustFileset = lib.fileset.unions [
          ./bindings/dart/rust
          ./bindings/kotlin/rust
          ./bindings/swift/rust
          ./bindings/go/rust
          ./bindings/go/uniffi.toml
          ./bindings/python/rust
        ];

        cratesWithoutItestFiles = lib.fileset.unions [
          (lib.fileset.difference ./crates (
            lib.fileset.unions [
              ./crates/cdk-integration-tests/tests
              ./crates/cdk-ffi/tests
            ]
          ))
          # crates/cdk-integration-tests/Cargo.toml declares these PostgreSQL
          # suites explicitly via [[test]], so Cargo checks their paths during
          # manifest loading; postgres-tests also compiles and runs them.
          ./crates/cdk-integration-tests/tests/signatory_rotation.rs
          ./crates/cdk-integration-tests/tests/replica_postgres.rs
        ];

        cleanRootFileset = lib.fileset.fromSource (lib.sources.cleanSource ./.);

        srcFileset = lib.fileset.intersection cleanRootFileset (
          lib.fileset.unions [
            ./Cargo.toml
            ./Cargo.lock
            ./clippy.toml
            ./README.md
            (lib.fileset.maybeMissing ./.cargo/config.toml)
            cratesWithoutItestFiles
            bindingsRustFileset
          ]
        );

        src = lib.fileset.toSource {
          root = ./.;
          fileset = srcFileset;
        };

        # Derivations that compile crates/cdk-integration-tests/tests/*.rs
        # (workspace-clippy-all-targets, itest-archive, nutshell-archive).
        srcWithItests = lib.fileset.toSource {
          root = ./.;
          fileset = lib.fileset.unions [
            srcFileset
            (lib.fileset.intersection cleanRootFileset ./crates/cdk-integration-tests/tests)
          ];
        };

        # Source for MSRV builds - uses Cargo.lock.msrv with MSRV-compatible deps
        srcMsrv = lib.fileset.toSource {
          root = ./.;
          fileset = lib.fileset.intersection cleanRootFileset (
            lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock.msrv
              ./clippy.toml
              ./README.md
              (lib.fileset.maybeMissing ./.cargo/config.toml)
              cratesWithoutItestFiles
              bindingsRustFileset
            ]
          );
        };

        # Vendor cargo dependencies
        cargoVendorDir = craneLib.vendorMultipleCargoDeps {
          inherit (craneLib.findCargoFiles src) cargoConfigs;
          cargoLockList = [
            ./Cargo.lock
          ];
        };

        # Vendor cargo dependencies for MSRV builds (Cargo.lock.msrv has different versions)
        cargoVendorDirMsrv = craneLib.vendorMultipleCargoDeps {
          inherit (craneLib.findCargoFiles srcMsrv) cargoConfigs;
          cargoLockList = [
            ./Cargo.lock.msrv
          ];
        };

        # Common args for all Crane builds
        commonCraneArgs = {
          inherit src version cargoVendorDir;
          pname = "cdk";

          nativeBuildInputs = with pkgs; [
            pkg-config
            protobuf
          ];

          buildInputs =
            with pkgs;
            [
              openssl
              sqlite
              zlib
            ]
            ++ libsDarwin;

          # Environment variables
          PROTOC = "${pkgs.protobuf}/bin/protoc";
          PROTOC_INCLUDE = "${pkgs.protobuf}/include";
          # reqwest's rustls platform verifier loads the native CA store while
          # building a client. Nix build sandboxes do not provide /etc/ssl.
          SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
        };

        # Common args for MSRV builds - uses srcMsrv with pinned deps
        # Override cargoLock and cargoVendorDir to use Cargo.lock.msrv instead of Cargo.lock
        commonCraneArgsMsrv = commonCraneArgs // {
          src = srcMsrv;
          cargoLock = ./Cargo.lock.msrv;
          cargoVendorDir = cargoVendorDirMsrv;
        };

        # Independent downstream resolution avoids LDK Node 0.7's rusqlite pin.
        # Keep these endpoints in sync with crates/cdk-sqlite/Cargo.toml.
        # Scoped to only the crates reachable from tests/rusqlite-compat so
        # unrelated workspace changes do not invalidate these MSRV checks.
        rusqliteCompatFileset = lib.fileset.intersection cleanRootFileset (
          lib.fileset.unions [
            ./Cargo.toml
            ./README.md
            ./crates/cashu
            ./crates/cdk-common
            ./crates/cdk-sql-common
            ./crates/cdk-sqlite
            ./crates/cdk-prometheus
            ./crates/cdk-http-client
            ./tests/rusqlite-compat/Cargo.toml
            ./tests/rusqlite-compat/src
            ./tests/rusqlite-compat/tests
          ]
        );

        rusqliteCompatSuites = lib.mapAttrs
          (endpoint: config:
            let
              lock = builtins.fromTOML (builtins.readFile config.cargoLock);
              sqlitePackages = builtins.filter (p: p.name == "rusqlite") lock.package;
              args = commonCraneArgs // {
                pname = "cdk-rusqlite-compat-${endpoint}";
                version = "0.0.0";
                src = lib.fileset.toSource {
                  root = ./.;
                  fileset = rusqliteCompatFileset;
                };
                cargoVendorDir = craneLibMsrv.vendorMultipleCargoDeps {
                  cargoLockList = [ config.cargoLock ];
                };
                cargoExtraArgs = "--locked --manifest-path tests/rusqlite-compat/Cargo.toml";
                # The nested workspace must use the target directory Crane caches.
                CARGO_TARGET_DIR = "target";
                postPatch = ''
                  sed -i -E \
                    -e '/^[[:space:]]*"bindings\/[^"]+",?[[:space:]]*$/d' \
                    -e 's/,[[:space:]]*"bindings\/[^"]+"//g' \
                    Cargo.toml
                  cp ${config.cargoLock} tests/rusqlite-compat/Cargo.lock
                '';
              };
              deps = craneLibMsrv.buildDepsOnly (args // {
                pname = "cdk-deps-rusqlite-compat-${endpoint}";
              });
            in
            assert map (p: p.version) sqlitePackages == [ config.version ];
            {
              inherit deps;
              check = craneLibMsrv.cargoTest (args // {
                cargoArtifacts = deps;
                doInstallCargoArtifacts = false;
              });
            })
          {
            min = {
              version = "0.31.0";
              cargoLock = ./tests/rusqlite-compat/Cargo.lock.min;
            };
            max = {
              version = "0.39.0";
              cargoLock = ./tests/rusqlite-compat/Cargo.lock;
            };
          };

        # Musl-targeting C compiler for crates that compile bundled C code
        # (libsqlite3-sys, secp256k1-sys, aws-lc-sys, etc.)
        muslCC = if muslTarget != null then pkgs.pkgsStatic.stdenv.cc else null;

        # Common args for static musl builds (Linux only)
        # Produces fully statically-linked binaries that run on any Linux system
        commonCraneArgsStatic =
          if muslTarget != null then
            (
              {
                inherit src version cargoVendorDir;
                pname = "cdk-static";

                # Cross-compile to musl for fully static linking
                CARGO_BUILD_TARGET = muslTarget;
                CARGO_BUILD_RUSTFLAGS = "-C target-feature=+crt-static";

                # Host-side build tools (run on build machine)
                nativeBuildInputs = with pkgs; [
                  pkg-config
                  protobuf
                  muslCC
                ];

                # Target-side libraries (musl static libs linked into the binary)
                buildInputs = with pkgsMusl; [
                  openssl.dev
                  zlib
                ];

                # Tell the cc crate and cargo to use the musl-targeting C compiler/linker
                TARGET_CC = "${muslCC}/bin/${muslCC.targetPrefix}cc";

                # Force static OpenSSL linking (needed by postgres/native-tls)
                OPENSSL_STATIC = "1";
                OPENSSL_DIR = "${pkgsMusl.openssl.dev}";
                OPENSSL_LIB_DIR = "${pkgsMusl.openssl.out}/lib";
                OPENSSL_INCLUDE_DIR = "${pkgsMusl.openssl.dev}/include";

                # Protobuf (build-time code generation, runs on host)
                PROTOC = "${pkgs.protobuf}/bin/protoc";
                PROTOC_INCLUDE = "${pkgs.protobuf}/include";

                # Tell pkg-config to find musl static libraries
                PKG_CONFIG_ALL_STATIC = "1";

                # Use the release-static profile for reproducible, optimized builds
                CARGO_PROFILE = "release-static";
              }
              // {
                # Dynamic attribute name for the cargo linker env var (arch-specific)
                ${cargoTargetEnvName} = "${muslCC}/bin/${muslCC.targetPrefix}cc";
              }
            )
          else
            null;

        # Build ALL dependencies once - published to the Attic cache by CI
        workspaceDeps = craneLib.buildDepsOnly (
          commonCraneArgs
          // {
            pname = "cdk-deps";
            # Build deps for workspace
            cargoExtraArgs = "--workspace";
          }
        );

        # Dependencies in the `ci` Cargo profile. `workspaceDeps` uses Crane's
        # default release profile, so dev-style CI derivations (clippy, unit
        # tests, docs, the nextest archive) could not reuse it and rebuilt the
        # whole dependency tree. Derivations that use this must pass
        # `--profile ci` (`--cargo-profile ci` for nextest) to every cargo call.
        workspaceDepsCi = craneLib.buildDepsOnly (
          commonCraneArgs
          // {
            pname = "cdk-deps-ci";
            CARGO_PROFILE = "ci";
            cargoExtraArgs = "--workspace";
          }
        );

        # The nextest archive selects only cdk-integration-tests, which
        # resolves dependency features differently from `--workspace`, so it
        # gets its own ci-profile dependency cache.
        itestDepsCi = craneLib.buildDepsOnly (
          commonCraneArgs
          // {
            pname = "cdk-itest-deps-ci";
            CARGO_PROFILE = "ci";
            cargoExtraArgs = "-p cdk-integration-tests";
          }
        );

        # MSRV dependencies (separate cache due to different toolchain)
        # Exclude cdk-redb (and its dependents) and cdk-cli from MSRV coverage
        workspaceDepsMsrv = craneLibMsrv.buildDepsOnly (
          commonCraneArgsMsrv
          // {
            pname = "cdk-deps-msrv";
            cargoExtraArgs = "--workspace --exclude cdk-redb --exclude cdk-integration-tests --exclude cdk-ffi-dart --exclude cdk-ffi-swift --exclude cdk-ffi-kotlin --exclude cdk-ffi-python --exclude cdk-cli";
          }
        );

        # Static musl dependencies (separate cache for static builds, Linux only)
        workspaceDepsStatic =
          if muslTarget != null then
            craneLibStatic.buildDepsOnly
              (
                commonCraneArgsStatic
                // {
                  pname = "cdk-deps-static";
                  # Cache only the static release binaries' dependency set. FFI
                  # binding crates build cdylibs, which musl targets do not support.
                  cargoExtraArgs = "-p cdk-mintd -p cdk-cli --features cdk-mintd/ldk-node,cdk-mintd/postgres,cdk-mintd/prometheus,cdk-mintd/redis";
                }
              )
          else
            null;

        # macOS release-static dependencies (matches mkDarwinPackage's CARGO_PROFILE)
        workspaceDepsDarwinStatic =
          if isDarwin then
            craneLib.buildDepsOnly
              (
                commonCraneArgs
                // {
                  pname = "cdk-deps-darwin-static";
                  CARGO_PROFILE = "release-static";
                  OPENSSL_STATIC = "1";
                  PKG_CONFIG_ALL_STATIC = "1";
                  cargoExtraArgs = "-p cdk-mintd -p cdk-cli --features cdk-mintd/ldk-node,cdk-mintd/postgres,cdk-mintd/prometheus,cdk-mintd/redis";
                }
              )
          else
            null;

        # WASM dependencies in the `ci` profile for all wasmChecks and wasmTests
        workspaceDepsWasm = craneLib.mkCargoDerivation (
          {
            inherit version cargoVendorDir;
            pname = "cdk-deps-wasm";
            src = craneLib.mkDummySrc commonCraneArgs;
            cargoArtifacts = null;
            CARGO_PROFILE = "ci";
            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = [ ];
            buildPhaseCargoCommand = ''
              ${lib.concatMapStringsSep "\n" (
                args: "cargo build --profile ci ${args} --target wasm32-unknown-unknown"
              ) (builtins.attrValues wasmChecks)}
              cargo test --profile ci -p cdk-common --lib --target wasm32-unknown-unknown --no-run
            '';
            doCheck = false;
            doInstallCargoArtifacts = true;
          }
          // wasmEnv
        );

        # Dependency layer on top of `workspaceDepsCi` for a check that selects
        # packages or features (`-p`, `--features`, `--exclude`). Cargo resolves
        # dependency features per selection, so such a check misses much of the
        # `--workspace` cache and would recompile those dependencies on every
        # run. `warmCommands` are the check's own cargo invocations, run against
        # Crane's dummy sources; only the artifacts that differ from
        # `workspaceDepsCi` are stored. Like the base cache, a layer changes
        # only with the lockfile, the manifests or its commands.
        mkDepsCiLayer =
          name: warmCommands:
          craneLib.mkCargoDerivation (
            commonCraneArgs
            // {
              pname = "cdk-deps-ci-${name}";
              src = craneLib.mkDummySrc commonCraneArgs;
              CARGO_PROFILE = "ci";
              cargoArtifacts = workspaceDepsCi;
              buildPhaseCargoCommand = warmCommands;
              doCheck = false;
              doInstallCargoArtifacts = true;
            }
          );

        # Warm the dependencies of `cargo test` commands without running them.
        warmTestCommands = lib.concatMapStringsSep "\n" (command: "${command} --no-run");

        # The cargo invocations of one clippy + test selection, shared by the
        # check and its dependency layer so both resolve the same features.
        clippyAndTestCommands = cargoArgs: {
          clippy = "cargo clippy --profile ci ${cargoArgs}";
          test = "cargo test --profile ci ${if builtins.match ".*cdk-cli.*" cargoArgs != null then "--bins" else "--lib"} ${cargoArgs}";
        };

        prUnitTestCommands = [
          "cargo test --profile ci --lib --workspace --exclude cdk-postgres --exclude cdk-integration-tests"
          "cargo test --profile ci --bins -p cdk-cli"
          "cargo test --profile ci --lib -p cdk-nostr --all-features"
        ];

        prFeatureTestCommands = [
          "cargo test --profile ci --lib -p cdk-sqlite --features sqlcipher"
          "cargo test --profile ci --bins -p cdk-cli --features redb"
          "cargo test --profile ci --lib -p cdk-common --no-default-features --features wallet"
          "cargo test --profile ci --lib -p cdk-common --no-default-features --features mint"
          "cargo test --profile ci --lib -p cdk-sql-common --no-default-features --features wallet"
          "cargo test --profile ci --lib -p cdk-sql-common --no-default-features --features mint"
        ];
        prFeatureCheckCommand = "cargo check --profile ci -p cdk-mintd --features redis";

        examplesCargoArgs = lib.concatMapStringsSep " " (name: "--example ${name}") exampleChecks;
        itestHarnessCargoArgs = lib.concatMapStringsSep " "
          (
            bin: "--bin ${bin}"
          )
          (builtins.attrValues itestHarnessBins);

        # One dependency layer per check, exposed as `deps-ci-<check>` packages
        # so CI can push them to the binary cache.
        ciDepsLayers =
          (builtins.mapAttrs
            (name: cargoArgsList:
              mkDepsCiLayer name (
                lib.concatMapStringsSep "\n"
                  (cargoArgs:
                    let
                      commands = clippyAndTestCommands cargoArgs;
                    in
                    ''
                      ${commands.clippy}
                      ${commands.test} --no-run
                    '')
                  cargoArgsList
              ))
            clippyAndTestChecks)
          // {
            pr-unit-tests = mkDepsCiLayer "pr-unit-tests" (warmTestCommands prUnitTestCommands);
            pr-feature-tests = mkDepsCiLayer "pr-feature-tests" ''
              ${warmTestCommands prFeatureTestCommands}
              ${prFeatureCheckCommand}
            '';
            postgres-tests = mkDepsCiLayer "postgres-tests" ''
              cargo clippy --profile ci -p cdk-postgres
              cargo test --profile ci -p cdk-postgres --no-run
              cargo test --profile ci -p cdk-integration-tests --test signatory_rotation --no-run
              cargo test --profile ci -p cdk-integration-tests --test replica_postgres --no-run
            '';
            doc-tests = mkDepsCiLayer "doc-tests" ''
              cargo test --profile ci --lib --workspace --no-run
            '';
            examples = mkDepsCiLayer "examples" ''
              cargo build --profile ci ${examplesCargoArgs}
            '';
            ffi = mkDepsCiLayer "ffi" ''
              cargo build --profile ci -p cdk-ffi --bins --lib
              cargo build --profile ci -p cdk-ffi-python --bins --lib
              cargo build --profile ci -p cdk-ffi-dart --bins --lib
              cargo build --profile ci -p cdk-ffi-kotlin --bins --lib
              cargo build --profile ci -p cdk-ffi-go --lib
            '';
            itest-harness = mkDepsCiLayer "itest-harness" ''
              cargo build --profile ci ${itestHarnessCargoArgs}
            '';
          };

        # Helper function to create combined clippy + test checks
        # Runs both in a single derivation to share build artifacts.
        # Now accepts a list of cargoArgs to run multiple checks sequentially.
        mkClippyAndTest =
          name: cargoArgsList:
          craneLib.mkCargoDerivation (
            commonCraneArgs
            // {
              pname = "cdk-check-${name}";
              cargoArtifacts = ciDepsLayers.${name};
              buildPhaseCargoCommand = builtins.concatStringsSep "\n" (
                builtins.map
                  (cargoArgs:
                    let
                      commands = clippyAndTestCommands cargoArgs;
                    in
                    ''
                      echo "Running check with args: ${cargoArgs}"
                      ${commands.clippy} -- -D warnings
                      ${commands.test}
                    '')
                  cargoArgsList
              );
              doCheck = false;
              installPhaseCommand = "mkdir -p $out";
              # These outputs are success markers; no later derivation consumes
              # their target directories.
              doInstallCargoArtifacts = false;
            }
          );

        # All examples built by one cargo invocation, so the workspace crates
        # compile once instead of once per example. The binaries run outside
        # the sandbox in CI because they need network access.
        examplesPackage = craneLib.mkCargoDerivation (
          commonCraneArgs
          // {
            pname = "cdk-examples";
            CARGO_PROFILE = "ci";
            cargoArtifacts = ciDepsLayers.examples;
            buildPhaseCargoCommand = "cargo build --profile ci ${examplesCargoArgs}";
            doCheck = false;
            installPhaseCommand = ''
              mkdir -p $out/bin
              ${lib.concatMapStringsSep "\n" (
                name: "cp target/ci/examples/${name} $out/bin/"
              ) exampleChecks}
            '';
            doInstallCargoArtifacts = false;
          }
        );

        # One package per example for CI and `nix flake check`. Building the
        # binary is the compile check, so checks and packages share it.
        mkExamplePackage =
          name:
          pkgs.runCommandLocal "cdk-example-${name}" { } ''
            mkdir -p $out/bin
            ln -s ${examplesPackage}/bin/${name} $out/bin/${name}
          '';

        # Helper function to create MSRV build checks
        mkMsrvBuild =
          name: cargoArgs:
          craneLibMsrv.cargoBuild (
            commonCraneArgsMsrv
            // {
              pname = "cdk-msrv-${name}";
              cargoArtifacts = workspaceDepsMsrv;
              cargoExtraArgs = "--locked ${cargoArgs}";
              doInstallCargoArtifacts = false;
            }
          );

        # Helper function to create WASM build checks
        # WASM builds don't need native libs like openssl
        mkWasmBuild =
          name: cargoArgs:
          craneLib.cargoBuild (
            {
              inherit src version cargoVendorDir;
              pname = "cdk-wasm-${name}";
              CARGO_PROFILE = "ci";
              cargoArtifacts = workspaceDepsWasm;
              cargoExtraArgs = "${cargoArgs} --target wasm32-unknown-unknown";
              # WASM doesn't need native build inputs
              nativeBuildInputs = with pkgs; [ pkg-config ];
              buildInputs = [ ];
              # Disable tests for WASM (can't run in sandbox)
              doCheck = false;
              doInstallCargoArtifacts = false;
            }
            // wasmEnv
          );

        # Doc tests check
        docTests = craneLib.cargoTest (
          commonCraneArgs
          // {
            pname = "cdk-doc-tests";
            CARGO_PROFILE = "ci";
            cargoArtifacts = ciDepsLayers.doc-tests;
            cargoTestExtraArgs = "--doc";
            doInstallCargoArtifacts = false;
          }
        );

        # Workspace-wide clippy check for all targets. This preserves the quick
        # check coverage while reusing the warmed Crane dependency derivation.
        workspaceClippyAllTargets = craneLib.mkCargoDerivation (
          commonCraneArgs
          // {
            src = srcWithItests;
            pname = "cdk-workspace-clippy-all-targets";
            cargoArtifacts = workspaceDepsCi;
            buildPhaseCargoCommand = "cargo clippy --profile ci --workspace --all-targets -- -D warnings";
            doCheck = false;
            installPhaseCommand = "mkdir -p $out";
            doInstallCargoArtifacts = false;
          }
        );

        # Strict docs check - build docs with warnings as errors
        # Uses mkCargoDerivation for custom RUSTDOCFLAGS
        strictDocs = craneLib.mkCargoDerivation (
          commonCraneArgs
          // {
            pname = "cdk-strict-docs";
            cargoArtifacts = workspaceDepsCi;
            buildPhaseCargoCommand = ''
              export RUSTDOCFLAGS="-D warnings"
              cargo doc --profile ci --no-deps \
                -p cashu \
                -p cdk-common \
                -p cdk-sql-common \
                -p cdk \
                -p cdk-redb \
                -p cdk-sqlite \
                -p cdk-axum \
                -p cdk-cln \
                -p cdk-lnd \
                -p cdk-fake-wallet \
                -p cdk-mint-rpc \
                -p cdk-payment-processor \
                -p cdk-signatory \
                -p cdk-cli \
                -p cdk-mintd
            '';
            doCheck = false;
            installPhaseCommand = "mkdir -p $out";
            doInstallCargoArtifacts = false;
          }
        );

        # ========================================
        # Language binding derivations
        # ========================================

        # Python FFI bindings: builds cdk-ffi cdylib + generates Python module
        pythonBindings = craneLib.mkCargoDerivation (
          commonCraneArgs
          // {
            pname = "cdk-python-bindings";
            CARGO_PROFILE = "ci";
            cargoArtifacts = ciDepsLayers.ffi;
            buildPhaseCargoCommand = ''
              LIB_EXT="${if isDarwin then "dylib" else "so"}"

              # Build both libcdk_ffi and uniffi-bindgen in one ci-profile pass
              cargo build --profile ci -p cdk-ffi --bins --lib

              # Generate Python bindings without recompiling in debug mode
              ./target/ci/uniffi-bindgen generate \
                --library "target/ci/libcdk_ffi.$LIB_EXT" \
                --language python \
                --out-dir target/bindings/python \
                --no-format
            '';
            doCheck = false;
            installPhaseCommand = ''
              LIB_EXT="${if isDarwin then "dylib" else "so"}"
              mkdir -p $out
              cp target/bindings/python/*.py $out/
              cp "target/ci/libcdk_ffi.$LIB_EXT" $out/
            '';
            doInstallCargoArtifacts = false;
          }
        );

        # Offline FFI Python tests (reuses cached pythonBindings without rebuilding Rust)
        ffiTests =
          pkgs.runCommand "cdk-ffi-tests"
            {
              nativeBuildInputs = [ pkgs.python3 ];
            }
            ''
              mkdir -p work/target/bindings/python work/crates/cdk-ffi
              cp -r ${pythonBindings}/* work/target/bindings/python/
              chmod -R u+w work/target/bindings/python
              cp -r ${./crates/cdk-ffi/tests} work/crates/cdk-ffi/tests
              cd work
              python3 crates/cdk-ffi/tests/test_transactions.py
              python3 crates/cdk-ffi/tests/test_kvstore.py
              python3 crates/cdk-ffi/tests/test_rate_limit.py
              python3 crates/cdk-ffi/tests/test_payment_request.py
              mkdir -p $out
            '';

        # Python package bindings: builds cdk-ffi-python cdylib + generates Python module
        cdkFfiPython = craneLib.mkCargoDerivation (
          commonCraneArgs
          // {
            pname = "cdk-ffi-python";
            CARGO_PROFILE = "ci";
            cargoArtifacts = ciDepsLayers.ffi;
            buildPhaseCargoCommand = ''
              LIB_EXT="${if isDarwin then "dylib" else "so"}"

              # Build both libcdk_ffi_python and uniffi-bindgen-python in one ci-profile pass
              cargo build --profile ci -p cdk-ffi-python --bins --lib

              CDK_FFI_LIB="target/ci/libcdk_ffi_python.$LIB_EXT"
              if [ ! -f "$CDK_FFI_LIB" ]; then
                echo "ERROR: Could not find $CDK_FFI_LIB"
                ls -la target/ci/libcdk_ffi* || true
                exit 1
              fi

              # Generate Python bindings without recompiling in debug mode
              ./target/ci/uniffi-bindgen-python generate \
                --library "$CDK_FFI_LIB" \
                --language python \
                --out-dir target/python-package-bindings \
                --no-format

              if ! grep -q "class Wallet" target/python-package-bindings/cdk_ffi.py; then
                echo "ERROR: uniffi-bindgen-python produced no usable bindings"
                exit 1
              fi
            '';
            doCheck = false;
            installPhaseCommand = ''
              LIB_EXT="${if isDarwin then "dylib" else "so"}"
              mkdir -p $out
              cp target/python-package-bindings/cdk_ffi.py $out/
              cp "target/ci/libcdk_ffi_python.$LIB_EXT" $out/
            '';
            doInstallCargoArtifacts = false;
          }
        );

        # Dart FFI bindings: builds cdk-ffi-dart cdylib + generates Dart source
        dartBindings = craneLib.mkCargoDerivation (
          commonCraneArgs
          // {
            pname = "cdk-dart-bindings";
            CARGO_PROFILE = "ci";
            cargoArtifacts = ciDepsLayers.ffi;
            buildPhaseCargoCommand = ''
              # Build both the Dart FFI cdylib and uniffi-bindgen-dart in one pass
              cargo build --profile ci -p cdk-ffi-dart --bins --lib

              LIB_EXT="${if isDarwin then "dylib" else "so"}"

              # Use the final cdk-ffi-dart shared library (contains UniFFI metadata)
              CDK_FFI_LIB="target/ci/libcdk_ffi_dart.$LIB_EXT"

              if [ ! -f "$CDK_FFI_LIB" ]; then
                echo "ERROR: Could not find $CDK_FFI_LIB"
                ls -la target/ci/libcdk_ffi* || true
                exit 1
              fi

              echo "Using library: $CDK_FFI_LIB"

              # Generate Dart bindings via the custom uniffi-bindgen binary
              # Must run from bindings/dart/rust/ so it finds uniffi.toml
              (cd bindings/dart/rust && \
                ../../../target/ci/uniffi-bindgen-dart \
                  "../../../$CDK_FFI_LIB" --out-dir ../../../target/dart-bindings)
            '';
            doCheck = false;
            installPhaseCommand = ''
              LIB_EXT="${if isDarwin then "dylib" else "so"}"
              mkdir -p $out/lib/src/generated $out/prebuilt/${hostTarget}
              cp target/dart-bindings/*.dart $out/lib/src/generated/
              # Stage under prebuilt/<triple>/ so hook/build.dart skips invoking cargo
              cp target/ci/libcdk_ffi_dart.$LIB_EXT $out/prebuilt/${hostTarget}/
            '';
            doInstallCargoArtifacts = false;
          }
        );

        # Kotlin JVM bindings: builds cdk-ffi-kotlin cdylib + generates Kotlin sources
        kotlinBindings = craneLib.mkCargoDerivation (
          commonCraneArgs
          // {
            pname = "cdk-kotlin-bindings";
            CARGO_PROFILE = "ci";
            cargoArtifacts = ciDepsLayers.ffi;
            buildPhaseCargoCommand = ''
              LIB_EXT="${if isDarwin then "dylib" else "so"}"

              # Build for host target (omit --target so Cargo reuses ciDepsLayers.ffi)
              cargo build --profile ci -p cdk-ffi-kotlin --bins --lib

              # Generate Kotlin bindings
              ./target/ci/uniffi-bindgen-kotlin generate \
                --library "target/ci/libcdk_ffi_kotlin.$LIB_EXT" \
                --language kotlin \
                --config bindings/kotlin/rust/uniffi.toml \
                --out-dir target/kotlin-bindings \
                --no-format
            '';
            doCheck = false;
            installPhaseCommand = ''
              LIB_EXT="${if isDarwin then "dylib" else "so"}"

              mkdir -p $out/cdk-jvm/src/main/kotlin
              mkdir -p $out/cdk-jvm/src/main/resources

              # Copy generated Kotlin sources
              cp -r target/kotlin-bindings/org $out/cdk-jvm/src/main/kotlin/

              # Copy native library
              cp "target/ci/libcdk_ffi_kotlin.$LIB_EXT" \
                "$out/cdk-jvm/src/main/resources/libcdk_ffi_kotlin.$LIB_EXT"

              # Strip debug symbols
              strip -x "$out/cdk-jvm/src/main/resources/libcdk_ffi_kotlin.$LIB_EXT" 2>/dev/null || true
            '';
            doInstallCargoArtifacts = false;
          }
        );

        uniffiBindgenGoSrc = pkgs.fetchFromGitHub {
          owner = "NordSecurity";
          repo = "uniffi-bindgen-go";
          rev = "v0.7.1+v0.31.0";
          hash = "sha256-ZoGxEWJKriGhe/nMpSbJF6pyyZQZLzdVervUrBzUM5k=";
        };

        uniffiBindgenGoPackageSrc = pkgs.runCommand "uniffi-bindgen-go-src" { } ''
          mkdir -p $out
          cp -r ${uniffiBindgenGoSrc}/bindgen/* $out/
          chmod -R u+w $out
          cp ${./nix/uniffi-bindgen-go.Cargo.lock} $out/Cargo.lock
          substituteInPlace $out/Cargo.toml \
            --replace-fail 'uniffi_bindgen.workspace = true' 'uniffi_bindgen = "0.31.0"' \
            --replace-fail 'uniffi_meta.workspace = true' 'uniffi_meta = "0.31.0"' \
            --replace-fail 'uniffi_udl.workspace = true' 'uniffi_udl = "0.31.0"'
        '';

        uniffiBindgenGo = pkgs.rustPlatform.buildRustPackage {
          pname = "uniffi-bindgen-go";
          version = "0.7.1+v0.31.0";

          src = uniffiBindgenGoPackageSrc;
          cargoLock.lockFile = ./nix/uniffi-bindgen-go.Cargo.lock;
          doCheck = false;
        };

        # Go FFI bindings: builds cdk-ffi-go cdylib + generates Go sources
        goBindings = craneLib.mkCargoDerivation (
          commonCraneArgs
          // {
            pname = "cdk-go-bindings";
            CARGO_PROFILE = "ci";
            cargoArtifacts = ciDepsLayers.ffi;
            nativeBuildInputs = commonCraneArgs.nativeBuildInputs ++ [
              pkgs.go
              uniffiBindgenGo
            ];
            buildPhaseCargoCommand = ''
              cargo build --profile ci -p cdk-ffi-go --lib

              LIB_EXT="${if isDarwin then "dylib" else "so"}"
              CDK_FFI_LIB="target/ci/libcdk_ffi_go.$LIB_EXT"
              export GOCACHE="$TMPDIR/go-cache"
              mkdir -p "$GOCACHE"

              if [ ! -f "$CDK_FFI_LIB" ]; then
                echo "ERROR: Could not find $CDK_FFI_LIB"
                ls -la target/ci/libcdk_ffi_go.* || true
                exit 1
              fi

              uniffi-bindgen-go \
                "$CDK_FFI_LIB" \
                --library \
                --config bindings/go/uniffi.toml \
                --out-dir target/go-bindings
            '';
            doCheck = false;
            installPhaseCommand = ''
              LIB_EXT="${if isDarwin then "dylib" else "so"}"

              mkdir -p $out/bindings $out/lib
              cp -r target/go-bindings/* $out/bindings/
              cp "target/ci/libcdk_ffi_go.$LIB_EXT" $out/lib/
            '';
            doInstallCargoArtifacts = false;
          }
        );

        # ========================================
        # Example definitions - single source of truth
        # ========================================
        exampleChecks = [
          "mint-token"
          "melt-token"
          "p2pk"
          "proof-selection"
          "wallet"
        ];

        # ========================================
        # Clippy + test check definitions - single source of truth
        # These run both clippy and unit tests in a single derivation
        # ========================================
        clippyAndTestChecks = {
          "core-cashu" = [
            "-p cashu"
            "-p cashu --no-default-features"
            "-p cashu --no-default-features --features wallet"
            "-p cashu --no-default-features --features mint"
          ];

          "core-common-http" = [
            "-p cdk-http-client"
            "-p cdk-http-client --no-default-features --features reqwest"
            "-p cdk-common"
            "-p cdk-common --no-default-features"
            "-p cdk-common --no-default-features --features wallet"
            "-p cdk-common --no-default-features --features mint"
            "-p cdk-common -p cdk-http-client --no-default-features --features cdk-common/wallet,cdk-common/http,cdk-http-client/bitreq"
            "-p cdk-common -p cdk-http-client --no-default-features --features cdk-common/wallet,cdk-common/http,cdk-http-client/reqwest"
            "-p cdk-common -p cdk-http-client --no-default-features --features cdk-common/mint,cdk-common/http,cdk-http-client/bitreq"
            "-p cdk-common -p cdk-http-client --no-default-features --features cdk-common/mint,cdk-common/http,cdk-http-client/reqwest"
          ];

          "core-sdk-baseline" = [
            "-p cdk -p cdk-http-client"
            "-p cdk --no-default-features"
          ];

          "core-sdk-wallet" = [
            "-p cdk --no-default-features --features bip353"
            "-p cdk -p cdk-http-client --no-default-features --features cdk/wallet,cdk-http-client/bitreq"
            "-p cdk -p cdk-http-client --no-default-features --features cdk/wallet,cdk-http-client/reqwest"
            "-p cdk -p cdk-http-client --no-default-features --features cdk/wallet,cdk/tor,cdk-http-client/bitreq"
            "-p cdk -p cdk-http-client --no-default-features --features cdk/wallet,cdk/npubcash,cdk-http-client/reqwest"
          ];

          "core-sdk-mint" = [
            "-p cdk -p cdk-http-client --no-default-features --features cdk/mint,cdk-http-client/bitreq"
            "-p cdk -p cdk-http-client --no-default-features --features cdk/mint,cdk-http-client/reqwest"
          ];

          "storage-and-cli" = [
            "-p cdk-sql-common"
            "-p cdk-sql-common --no-default-features --features wallet"
            "-p cdk-sql-common --no-default-features --features mint"
            "-p cdk-redb"
            "-p cdk-sqlite"
            "-p cdk-sqlite --features sqlcipher"
            "-p cdk-cli"
            "-p cdk-cli --features sqlcipher"
            "-p cdk-cli --features redb"
          ];

          "lightning-and-api" = [
            "-p cdk-axum"
            "-p cdk-axum --no-default-features"
            "-p cdk-axum --no-default-features --features redis"
            "-p cdk-bdk"
            "-p cdk-cln"
            "-p cdk-lnd"
            "-p cdk-fake-wallet -p cdk-http-client --no-default-features --features cdk-http-client/bitreq"
            "-p cdk-payment-processor"
            "-p cdk-ldk-node"
            "-p cdk-nostr -p cdk-http-client --no-default-features --features cdk-nostr/npubcash,cdk-http-client/bitreq"
          ];

          "mintd-main" = [
            "-p cdk-mintd"
            "-p cdk-mintd --features redis"
            "-p cdk-mintd --features sqlcipher"
            "-p cdk-signatory"
            "-p cdk-mint-rpc"
            "-p cdk-prometheus"
            "-p cdk-ffi"
          ];

          "mintd-backends-sqlite" = [
            "-p cdk-mintd --no-default-features --features lnd,sqlite"
            "-p cdk-mintd --no-default-features --features fakewallet,sqlite"
            "-p cdk-mintd --no-default-features --features grpc-processor,sqlite"
            "-p cdk-mintd --no-default-features --features management-rpc,lnd,sqlite"
            "-p cdk-mintd --no-default-features --features cln,sqlite"
          ];

          "mintd-backends-postgres" = [
            "-p cdk-mintd --no-default-features --features cln,postgres"
            "-p cdk-mintd --no-default-features --features lnd,postgres"
            "-p cdk-mintd --no-default-features --features fakewallet,postgres"
            "-p cdk-mintd --no-default-features --features grpc-processor,postgres"
            "-p cdk-mintd --no-default-features --features management-rpc,cln,postgres"
          ];
        };

        # ========================================
        # MSRV build check definitions
        # ========================================
        msrvChecks = {
          # Core library with all features
          "cdk-all-features" = "-p cdk --features \"mint,wallet\"";

          # Mintd with all backends, databases, and features
          "cdk-mintd-all" =
            "-p cdk-mintd --no-default-features --features \"cln,lnd,fakewallet,ldk-node,grpc-processor,sqlite,postgres,redis,management-rpc\"";

          # Minimal builds to ensure no-default-features works
          "cdk-wallet-only" = "-p cdk -p cdk-http-client --no-default-features --features cdk/wallet,cdk-http-client/bitreq";
        };

        # ========================================
        # WASM build check definitions
        # ========================================
        wasmChecks = {
          "cdk" = "-p cdk";
          "cdk-no-default" = "-p cdk --no-default-features";
          "cdk-wallet" = "-p cdk --no-default-features --features wallet";
        };

        # wasm-bindgen refuses a CLI built for a different schema version, and
        # nixpkgs only packages some versions, so the CLI comes from the crate at
        # whatever version the lockfile resolved. On a bump, fetchCrate and then
        # fetchCargoVendor each fail with the hash to paste in.
        wasmBindgenCli =
          let
            lock = builtins.fromTOML (builtins.readFile ./Cargo.lock);
            version =
              (builtins.head
                (builtins.filter (p: p.name == "wasm-bindgen") lock.package)
              ).version;
          in
          pkgsUnstable.buildWasmBindgenCli rec {
            src = pkgsUnstable.fetchCrate {
              pname = "wasm-bindgen-cli";
              inherit version;
              hash = "sha256-9Og1O/6/VC3sc5hBjoIWBErmLW2UHGMsTQO+6+m/dng=";
            };

            cargoDeps = pkgsUnstable.rustPlatform.fetchCargoVendor {
              inherit src;
              inherit (src) pname version;
              hash = "sha256-j81sUf1m5yXU4FJfGj7GV+hdqVCV8mRmNb0QIsMCjqw=";
            };
          };

        # secp256k1-sys and minicov compile C for wasm32 and carry their own
        # headers, but the native stdenv CC emits host objects that only fail once
        # a wasm test binary is linked, which the library-only checks never do.
        wasmEnv = {
          CC_wasm32_unknown_unknown = "${pkgs.llvmPackages.clang-unwrapped}/bin/clang";
          AR_wasm32_unknown_unknown = "${pkgs.llvmPackages.llvm}/bin/llvm-ar";
          CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER = "wasm-bindgen-test-runner";
        };

        # Unlike the wasm build checks this links and runs a real wasm binary, so
        # it needs the cross compiler settings and node.
        wasmTests = craneLib.cargoTest (
          {
            inherit src version cargoVendorDir;
            pname = "cdk-wasm-tests";
            CARGO_PROFILE = "ci";
            cargoArtifacts = workspaceDepsWasm;
            cargoExtraArgs = "-p cdk-common --target wasm32-unknown-unknown";
            cargoTestExtraArgs = "--lib";
            nativeBuildInputs = [
              pkgs.pkg-config
              pkgs.nodejs
              wasmBindgenCli
            ];
            buildInputs = [ ];
            doInstallCargoArtifacts = false;
          }
          // wasmEnv
        );

        # Common inputs
        envVars = {
          # rust analyzer needs  NIX_PATH for some reason.
          NIX_PATH = "nixpkgs=${inputs.nixpkgs}";
        }
        // wasmEnv;

        baseBuildInputs =
          with pkgs;
          [
            # Add additional build inputs here
            git
            pkg-config
            curl
            cachix
            jq
            just
            protobuf
            buf
            nixpkgs-fmt
            typos
            actionlint
            tokei

            cargo-outdated
            cargo-deny
            cargo-mutants
            cargo-fuzz
            cargo-nextest

            # wasm-bindgen-test-runner drives the wasm tests through node
            nodejs
            wasmBindgenCli

            # Database
            postgresql_16
            startPostgres
            stopPostgres
            pgStatus
            pgConnect

            # Redis
            redis
            startRedisSingle
            stopRedisSingle
            startRedisCluster
            stopRedisCluster

            # Needed for github ci
            libz
          ]
          ++ libsDarwin;

        regtestBuildInputs =
          (with pkgsUnstable; [
            lnd
            clightning
            bitcoind
          ])
          ++ (with pkgs; [
            mprocs
            nostr-rs-relay
          ])
          # Integration-test cleanup starts the regtest process tree in a
          # dedicated session on Linux and uses procps to catch any child that
          # daemonizes out of that group. Bash job control is the portable
          # fallback on Darwin, where these Linux tools are unavailable.
          ++ lib.optionals pkgs.stdenv.hostPlatform.isLinux [
            pkgs.procps
            pkgs.util-linux
          ];

        commonShellHook = ''
          # Needed for github ci
          export LD_LIBRARY_PATH=${pkgs.lib.makeLibraryPath [ pkgs.zlib ]}:$LD_LIBRARY_PATH
        '';

        dockerShellHook = ''
          # Ensure Docker is available
          if ! command -v docker &> /dev/null; then
            echo "Docker is not installed or not in PATH"
            echo "Please install Docker to run integration tests"
            exit 1
          fi
          echo "Docker is available at $(command -v docker)"
          echo "Docker version: $(docker --version)"
        '';

        pgShellHook = ''
          # PostgreSQL environment variables
          export CDK_MINTD_DATABASE_URL="postgresql://${postgresConf.pgUser}:${postgresConf.pgPassword}@localhost:${postgresConf.pgPort}/${postgresConf.pgDatabase}"

          # Informational banner goes to stderr so it never corrupts the stdout of
          # commands run via `nix develop --command ... > file` (e.g. CI schema dumps).
          echo "" >&2
          echo "PostgreSQL commands available:" >&2
          echo "  start-postgres  - Initialize and start PostgreSQL" >&2
          echo "  stop-postgres   - Stop PostgreSQL (run before exiting)" >&2
          echo "  pg-status       - Check PostgreSQL status" >&2
          echo "  pg-connect      - Connect to PostgreSQL with psql" >&2
          echo "" >&2
        '';

        redisShellHook = ''
          # Redis environment variables (single-node defaults)
          export CDK_MINTD_CACHE_REDIS_URL="redis://127.0.0.1:6379"
          export CDK_MINTD_CACHE_REDIS_CLUSTER_NODES="redis://127.0.0.1:7001,redis://127.0.0.1:7002,redis://127.0.0.1:7003"

          echo "" >&2
          echo "Redis commands available:" >&2
          echo "  start-redis-single   - Start a single-node Redis on port 6379" >&2
          echo "  stop-redis-single    - Stop the single-node Redis" >&2
          echo "  start-redis-cluster  - Start a 3-node Redis cluster on ports 7001-7003" >&2
          echo "  stop-redis-cluster   - Stop the Redis cluster" >&2
          echo "" >&2
        '';

        # PostgreSQL configuration
        postgresConf = {
          pgUser = "cdk_user";
          pgPassword = "cdk_password";
          pgDatabase = "cdk_mint";
          pgPort = "5432";
        };

        # Script to start PostgreSQL
        startPostgres = pkgs.writeShellScriptBin "start-postgres" ''
          set -e
          PGDATA="$PWD/.pg_data"
          PGPORT="${postgresConf.pgPort}"
          PGUSER="${postgresConf.pgUser}"
          PGPASSWORD="${postgresConf.pgPassword}"
          PGDATABASE="${postgresConf.pgDatabase}"

          start_postgres_server() {
            # Override old clusters too: a .pg_data created before this fix can
            # still contain an absolute Unix-socket directory that is no longer
            # valid after moving the workspace.
            if ! ${pkgs.postgresql_16}/bin/pg_ctl \
              -D "$PGDATA" \
              -l "$PGDATA/logfile" \
              -o "-c unix_socket_directories=" \
              start; then
              echo "PostgreSQL failed to start. Server log:" >&2
              if [ -f "$PGDATA/logfile" ]; then
                cat "$PGDATA/logfile" >&2
              else
                echo "No PostgreSQL logfile was created." >&2
              fi
              return 1
            fi
          }

          # Stop any existing instance first
          if [ -d "$PGDATA" ] && ${pkgs.postgresql_16}/bin/pg_ctl -D "$PGDATA" status > /dev/null 2>&1; then
            echo "Stopping existing PostgreSQL instance..."
            ${pkgs.postgresql_16}/bin/pg_ctl -D "$PGDATA" stop > /dev/null 2>&1
          fi

          if [ ! -d "$PGDATA" ]; then
            echo "Initializing PostgreSQL database..."
            ${pkgs.postgresql_16}/bin/initdb -D "$PGDATA" --auth=trust --no-locale --encoding=UTF8

            # Configure PostgreSQL
            echo "listen_addresses = 'localhost'" >> "$PGDATA/postgresql.conf"
            echo "port = $PGPORT" >> "$PGDATA/postgresql.conf"
            # All clients use TCP. Disabling Unix sockets avoids PostgreSQL's
            # short Unix-socket pathname limit in deeply nested CI workspaces.
            printf "unix_socket_directories = '%s'\n" "" >> "$PGDATA/postgresql.conf"

            # Start temporarily to create user and database
            start_postgres_server
            sleep 2

            # Create user and database
            ${pkgs.postgresql_16}/bin/createuser -h localhost -p $PGPORT -s "$PGUSER" || true
            ${pkgs.postgresql_16}/bin/psql -h localhost -p $PGPORT -c "ALTER USER $PGUSER WITH PASSWORD '$PGPASSWORD';" postgres
            ${pkgs.postgresql_16}/bin/createdb -h localhost -p $PGPORT -O "$PGUSER" "$PGDATABASE" || true

            ${pkgs.postgresql_16}/bin/pg_ctl -D "$PGDATA" stop
            echo "PostgreSQL initialized."
          fi

          echo "Starting PostgreSQL on port $PGPORT..."
          start_postgres_server
          echo "PostgreSQL started. Connection URL: postgresql://$PGUSER:$PGPASSWORD@localhost:$PGPORT/$PGDATABASE"
        '';

        # Script to stop PostgreSQL
        stopPostgres = pkgs.writeShellScriptBin "stop-postgres" ''
          PGDATA="$PWD/.pg_data"
          if [ -d "$PGDATA" ]; then
            echo "Stopping PostgreSQL..."
            ${pkgs.postgresql_16}/bin/pg_ctl -D "$PGDATA" stop || echo "PostgreSQL was not running."
          else
            echo "No PostgreSQL data directory found."
          fi
        '';

        # Script to check PostgreSQL status
        pgStatus = pkgs.writeShellScriptBin "pg-status" ''
          PGDATA="$PWD/.pg_data"
          if [ -d "$PGDATA" ]; then
            ${pkgs.postgresql_16}/bin/pg_ctl -D "$PGDATA" status
          else
            echo "No PostgreSQL data directory found. Run 'start-postgres' first."
          fi
        '';

        # Script to connect to PostgreSQL
        pgConnect = pkgs.writeShellScriptBin "pg-connect" ''
          ${pkgs.postgresql_16}/bin/psql "postgresql://${postgresConf.pgUser}:${postgresConf.pgPassword}@localhost:${postgresConf.pgPort}/${postgresConf.pgDatabase}"
        '';

        # Script to start a 3-node Redis cluster (ports 7001-7003)
        startRedisCluster = pkgs.writeShellScriptBin "start-redis-cluster" ''
          set -e
          REDIS_DIR="$PWD/.redis_cluster"
          mkdir -p "$REDIS_DIR"

          _start_node() {
            local port=$1
            local pidfile="$REDIS_DIR/redis-$port.pid"

            # Skip if already running
            _pid=""
            [ -f "$pidfile" ] && _pid=$(cat "$pidfile" 2>/dev/null || true)
            if [ -n "$_pid" ] && kill -0 "$_pid" 2>/dev/null; then
              echo "Redis node on port $port already running (pid $_pid)"
              return
            fi

            ${pkgs.redis}/bin/redis-server \
              --port $port \
              --cluster-enabled yes \
              --cluster-config-file "$REDIS_DIR/nodes-$port.conf" \
              --cluster-node-timeout 5000 \
              --cluster-announce-ip 127.0.0.1 \
              --appendonly no \
              --save "" \
              --daemonize yes \
              --logfile "$REDIS_DIR/redis-$port.log" \
              --pidfile "$pidfile"

            echo "Started Redis node on port $port"
          }

          echo "Starting Redis cluster nodes..."
          _start_node 7001
          _start_node 7002
          _start_node 7003

          # Wait for all nodes to be ready
          echo "Waiting for nodes to be ready..."
          for port in 7001 7002 7003; do
            ready=0
            for i in $(seq 1 20); do
              if ${pkgs.redis}/bin/redis-cli -p $port ping 2>/dev/null | grep -q PONG; then
                ready=1
                break
              fi
              sleep 0.5
            done
            if [ "$ready" -eq 0 ]; then
              echo "ERROR: Redis node on port $port failed to start within 10 seconds" >&2
              exit 1
            fi
          done

          # Create the cluster if not already formed
          CLUSTER_STATE=$(${pkgs.redis}/bin/redis-cli -p 7001 cluster info 2>/dev/null | grep cluster_state | cut -d: -f2 | tr -d '[:space:]')
          if [ "$CLUSTER_STATE" = "ok" ]; then
            echo "Redis cluster already initialized"
          else
            echo "Forming Redis cluster..."
            ${pkgs.redis}/bin/redis-cli --cluster create \
              127.0.0.1:7001 127.0.0.1:7002 127.0.0.1:7003 \
              --cluster-replicas 0 --cluster-yes
          fi

          echo "Redis cluster ready. Nodes: redis://127.0.0.1:7001, redis://127.0.0.1:7002, redis://127.0.0.1:7003"
        '';

        # Script to stop the Redis cluster
        stopRedisCluster = pkgs.writeShellScriptBin "stop-redis-cluster" ''
          REDIS_DIR="$PWD/.redis_cluster"
          for port in 7001 7002 7003; do
            pidfile="$REDIS_DIR/redis-$port.pid"
            if [ -f "$pidfile" ]; then
              pid=$(cat "$pidfile")
              if kill -0 "$pid" 2>/dev/null; then
                echo "Stopping Redis node on port $port (pid $pid)..."
                kill "$pid"
              else
                echo "Redis node on port $port not running (stale pid file)"
              fi
              rm -f "$pidfile"
            else
              echo "No pid file for Redis node on port $port"
            fi
          done
          echo "Redis cluster stopped."
        '';

        # Script to start a single-node Redis (port 6379)
        startRedisSingle = pkgs.writeShellScriptBin "start-redis-single" ''
          set -e
          REDIS_DIR="$PWD/.redis_single"
          mkdir -p "$REDIS_DIR"
          PIDFILE="$REDIS_DIR/redis-6379.pid"

          # Skip if already running
          _pid=""
          [ -f "$PIDFILE" ] && _pid=$(cat "$PIDFILE" 2>/dev/null || true)
          if [ -n "$_pid" ] && kill -0 "$_pid" 2>/dev/null; then
            echo "Single-node Redis already running (pid $_pid)"
            exit 0
          fi

          ${pkgs.redis}/bin/redis-server \
            --port 6379 \
            --appendonly no \
            --save "" \
            --daemonize yes \
            --logfile "$REDIS_DIR/redis-6379.log" \
            --pidfile "$PIDFILE"

          # Wait for the node to be ready
          ready=0
          for i in $(seq 1 20); do
            if ${pkgs.redis}/bin/redis-cli -p 6379 ping 2>/dev/null | grep -q PONG; then
              ready=1
              break
            fi
            sleep 0.5
          done
          if [ "$ready" -eq 0 ]; then
            echo "ERROR: Single-node Redis failed to start within 10 seconds" >&2
            exit 1
          fi

          echo "Single-node Redis ready at redis://127.0.0.1:6379"
        '';

        # Script to stop the single-node Redis
        stopRedisSingle = pkgs.writeShellScriptBin "stop-redis-single" ''
          REDIS_DIR="$PWD/.redis_single"
          PIDFILE="$REDIS_DIR/redis-6379.pid"
          if [ -f "$PIDFILE" ]; then
            pid=$(cat "$PIDFILE")
            if kill -0 "$pid" 2>/dev/null; then
              echo "Stopping single-node Redis (pid $pid)..."
              kill "$pid"
            else
              echo "Single-node Redis not running (stale pid file)"
            fi
            rm -f "$PIDFILE"
          else
            echo "No pid file for single-node Redis"
          fi
          echo "Single-node Redis stopped."
        '';

        # Helper to build a statically-linked binary package (Linux only)
        # bin: the cargo binary name (e.g. "cdk-mintd")
        # name: the output binary name prefix (e.g. "cdk-mintd-ldk")
        # cargoExtraArgs: additional cargo args (e.g. "--bin cdk-mintd --features ldk-node")
        staticVersion = if commonCraneArgsStatic != null then commonCraneArgsStatic.version else version;
        mkStaticPackage =
          if muslTarget != null then
            (
              { bin
              , name
              , cargoExtraArgs
              ,
              }:
              craneLibStatic.buildPackage (
                commonCraneArgsStatic
                // {
                  pname = name;
                  cargoArtifacts = workspaceDepsStatic;
                  inherit cargoExtraArgs;
                  nativeBuildInputs = commonCraneArgsStatic.nativeBuildInputs ++ [
                    pkgs.removeReferencesTo
                  ];
                  installPhaseCommand = ''
                    mkdir -p $out/bin
                    cp target/${muslTarget}/release-static/${bin} $out/bin/${name}-${staticVersion}-${archSuffix}
                  '';
                  # Strip Nix store references from binaries for reproducibility
                  postFixup = ''
                    find "$out" -type f -executable -exec remove-references-to -t ${static_toolchain} '{}' +
                  '';
                }
              )
            )
          else
            null;

        # Helper to build a macOS release binary package
        # Uses the same release-static Cargo profile for consistent optimization settings
        # Non-system libraries (openssl, sqlite, zlib, libiconv) are statically linked
        # to avoid embedding Nix store dylib paths in the distributed binary.
        # A postFixup safety net rewrites any remaining Nix store refs to system paths.
        # bin: the cargo binary name (e.g. "cdk-mintd")
        # name: the output binary name prefix (e.g. "cdk-mintd-ldk")
        # cargoExtraArgs: additional cargo args (e.g. "--bin cdk-mintd --features ldk-node")
        mkDarwinPackage =
          { bin
          , name
          , cargoExtraArgs
          ,
          }:
          craneLib.buildPackage (
            commonCraneArgs
            // {
              pname = name;
              cargoArtifacts = workspaceDepsDarwinStatic;
              inherit cargoExtraArgs;
              CARGO_PROFILE = "release-static";

              # Static-link non-system libraries so the binary doesn't reference
              # Nix store paths for openssl, sqlite, zlib, libiconv, etc.
              OPENSSL_STATIC = "1";
              PKG_CONFIG_ALL_STATIC = "1";
              doNotSign = true;
              darwinDontCodeSign = true;

              installPhaseCommand = ''
                mkdir -p $out/bin
                cp target/release-static/${bin} $out/bin/${name}-${version}-${archSuffix}
              '';

              # Safety net: rewrite any remaining Nix store dylib references to
              # their macOS system equivalents so the binary is fully portable.
              # We unconditionally rewrite to /usr/lib/ without checking file existence
              # because macOS 11+ stores system dylibs in a shared cache (dyld resolves
              # them at runtime even though the individual .dylib files may not be on disk).
              postFixup = ''
                for f in $out/bin/*; do
                  nix_store_libs="$(
                    otool -L "$f" | tail -n +2 | awk '/\/nix\/store/ { print $1 }'
                  )"
                  if [ -n "$nix_store_libs" ]; then
                    echo "$nix_store_libs" | while IFS= read -r lib; do
                      base=$(basename "$lib")
                      echo "Rewriting Nix store dylib ref: $lib -> /usr/lib/$base"
                      install_name_tool -change "$lib" "/usr/lib/$base" "$f"
                    done
                  fi

                  nix_store_rpaths="$(
                    otool -l "$f" | awk '
                      $1 == "cmd" && $2 == "LC_RPATH" { in_rpath = 1; next }
                      in_rpath && $1 == "path" {
                        print $2
                        in_rpath = 0
                      }
                    ' | awk '/^\/nix\/store/ { print }'
                  )"
                  if [ -n "$nix_store_rpaths" ]; then
                    echo "$nix_store_rpaths" | while IFS= read -r rpath; do
                      echo "Removing Nix store rpath: $rpath"
                      install_name_tool -delete_rpath "$rpath" "$f"
                    done
                  fi

                  # Fail the build if any runtime Mach-O references still point into the Nix store.
                  # This prevents silently shipping binaries that depend on Nix-specific loader paths.
                  remaining_libs=$(otool -L "$f" | tail -n +2 | grep '/nix/store' || true)
                  remaining_rpaths=$(otool -l "$f" | awk '
                    $1 == "cmd" && $2 == "LC_RPATH" { in_rpath = 1; next }
                    in_rpath && $1 == "path" {
                      print $2
                      in_rpath = 0
                    }
                  ' | grep '^/nix/store' || true)

                  if [ -n "$remaining_libs$remaining_rpaths" ]; then
                    echo "ERROR: Binary still references Nix store paths after fixup:"
                    if [ -n "$remaining_libs" ]; then
                      echo "$remaining_libs"
                    fi
                    if [ -n "$remaining_rpaths" ]; then
                      echo "$remaining_rpaths"
                    fi
                    echo "The binary would fail on systems without Nix installed."
                    exit 1
                  fi

                  # The install_name_tool changes happen after the usual
                  # signing hooks, so refresh the ad-hoc signature.
                  signIfRequired "$f"
                done
              '';
            }
          );

        # ========================================
        # Integration test harness binaries (pre-built via Crane, published to the Attic cache)
        # These are used by CI integration test scripts instead of cargo build/run
        # ========================================
        mkItestBinary =
          name: cargoExtraArgs:
          craneLib.buildPackage (
            commonCraneArgs
            // {
              pname = "cdk-itest-${name}";
              CARGO_PROFILE = "ci";
              cargoArtifacts = ciDepsLayers.itest-harness;
              inherit cargoExtraArgs;
              # Only install the specific binary, not the entire workspace
              doCheck = false;
            }
          );

        # Harness binaries that share the default feature set, built by one
        # cargo invocation so the workspace crates compile once instead of
        # once per binary. Including cdk-mintd here covers both grpc-processor
        # and fakewallet/sqlite, eliminating separate cdk-mintd builds.
        itestHarnessBins = {
          start-fake-mint = "start_fake_mint";
          start-regtest-mints = "start_regtest_mints";
          start-fake-auth-mint = "start_fake_auth_mint";
          start-regtest = "start_regtest";
          signatory = "signatory";
          cdk-payment-processor = "cdk-payment-processor";
          cdk-mintd-grpc = "cdk-mintd";
        };

        itestHarness = mkItestBinary "harness" itestHarnessCargoArgs;

        # Keep one package per binary for the dev shells, CI and `just`.
        itestBinaries =
          builtins.mapAttrs
            (
              name: bin:
                pkgs.runCommandLocal "cdk-itest-${name}" { } ''
                  mkdir -p $out/bin
                  ln -s ${itestHarness}/bin/${bin} $out/bin/${bin}
                ''
            )
            itestHarnessBins;

        # Nextest archive for integration tests (pre-compiled test binaries)
        mkItestArchive = name: cargoExtraArgs: craneLib.mkCargoDerivation (
          commonCraneArgs
          // {
            src = srcWithItests;
            pname = name;
            cargoArtifacts = itestDepsCi;
            nativeBuildInputs = commonCraneArgs.nativeBuildInputs ++ [
              pkgs.cargo-nextest
            ];
            buildPhaseCargoCommand = ''
              mkdir -p $out
              cargo nextest archive \
                --cargo-profile ci \
                ${cargoExtraArgs} \
                --archive-file $out/itest-archive.tar.zst
            '';
            doCheck = false;
            installPhaseCommand = "";
            # mkCargoDerivation would otherwise also compress the whole cargo
            # target dir into $out/target.tar.zst (crane's cargoArtifacts
            # mechanism). Nothing consumes this package's artifacts and the
            # extra tarball (~4.7 GB) nearly doubles the store path that binary
            # caches have to push and every runner has to pull, so skip it.
            doInstallCargoArtifacts = false;
          }
        );

        itestArchive = mkItestArchive "cdk-itest-archive" "-p cdk-integration-tests";

        # Reuse the integration dependency build without downloading and
        # extracting every integration-test binary for the Nutshell jobs.
        nutshellArchive = mkItestArchive "cdk-nutshell-archive" (
          "-p cdk-integration-tests --test happy_path_mint_wallet --test test_fees"
        );

        # Common arguments can be set here to avoid repeating them later
        nativeBuildInputs = [
          #Add additional build inputs here
        ]
        ++ lib.optionals isDarwin [
          # Additional darwin specific native inputs can be set here
        ];

        defaultPackage =
          if muslTarget != null then
            mkStaticPackage
              {
                bin = "cdk-mintd";
                name = "cdk-mintd";
                cargoExtraArgs = "--bin cdk-mintd --features postgres,prometheus,redis";
              }
          else
            mkDarwinPackage {
              bin = "cdk-mintd";
              name = "cdk-mintd";
              cargoExtraArgs = "--bin cdk-mintd --features postgres,prometheus,redis";
            };
      in
      {
        # Expose deps for explicit cache warming
        packages = {
          default = defaultPackage;
          attic-client = pkgs.attic-client;
          deps = workspaceDeps;
          deps-ci = workspaceDepsCi;
          itest-deps-ci = itestDepsCi;
          deps-msrv = workspaceDepsMsrv;
          deps-wasm = workspaceDepsWasm;
          examples = examplesPackage;
          # Language bindings (cached cdylib + uniffi codegen)
          python-bindings = pythonBindings;
          cdk-ffi-python = cdkFfiPython;
          dart-bindings = dartBindings;
          kotlin-bindings = kotlinBindings;
          go-bindings = goBindings;
        }
        # Static build deps (Linux only)
        // lib.optionalAttrs (muslTarget != null) {
          deps-static = workspaceDepsStatic;
        }
        # Darwin release-static build deps (macOS only)
        // lib.optionalAttrs isDarwin {
          deps-darwin-static = workspaceDepsDarwinStatic;
        }
        # Static binary packages (fully statically-linked, Linux only)
        // lib.optionalAttrs (muslTarget != null) {
          cdk-mintd-static = defaultPackage;

          cdk-mintd-ldk-static = mkStaticPackage {
            bin = "cdk-mintd";
            name = "cdk-mintd-ldk";
            cargoExtraArgs = "--bin cdk-mintd --features ldk-node,postgres,prometheus,redis";
          };

          cdk-cli-static = mkStaticPackage {
            bin = "cdk-cli";
            name = "cdk-cli";
            cargoExtraArgs = "--bin cdk-cli";
          };
        }
        # macOS release binary packages (dynamically linked, Apple Silicon only)
        // lib.optionalAttrs isDarwin {
          cdk-mintd-darwin = defaultPackage;

          cdk-mintd-ldk-darwin = mkDarwinPackage {
            bin = "cdk-mintd";
            name = "cdk-mintd-ldk";
            cargoExtraArgs = "--bin cdk-mintd --features ldk-node,postgres,prometheus,redis";
          };

          cdk-cli-darwin = mkDarwinPackage {
            bin = "cdk-cli";
            name = "cdk-cli";
            cargoExtraArgs = "--bin cdk-cli";
          };
        }
        # Integration test harness binaries (pre-built for CI)
        // itestBinaries
        // {
          itest-archive = itestArchive;
          nutshell-archive = nutshellArchive;
        }
        # Example packages (binaries that can be run outside sandbox with network access)
        // (builtins.listToAttrs (
          map
            (name: {
              name = "example-${name}";
              value = mkExamplePackage name;
            })
            exampleChecks
        ))
        # Per-check dependency layers (`deps-ci-<check>`) and rusqlite-compat deps for cache pushes
        // lib.mapAttrs' (name: layer: lib.nameValuePair "deps-ci-${name}" layer) ciDepsLayers
        // lib.mapAttrs' (endpoint: suite: lib.nameValuePair "deps-rusqlite-compat-${endpoint}" suite.deps) rusqliteCompatSuites;
        checks =
          lib.mapAttrs' (endpoint: suite: lib.nameValuePair "rusqlite-compat-${endpoint}" suite.check) rusqliteCompatSuites
          //
          # Generate clippy + test checks from clippyAndTestChecks attrset
          (builtins.mapAttrs (name: args: mkClippyAndTest name args) clippyAndTestChecks)
          # Generate MSRV build checks (prefixed with msrv-)
          // (builtins.listToAttrs (
            map
              (name: {
                name = "msrv-${name}";
                value = mkMsrvBuild name msrvChecks.${name};
              })
              (builtins.attrNames msrvChecks)
          ))
          # Generate WASM build checks (prefixed with wasm-)
          // (builtins.listToAttrs (
            map
              (name: {
                name = "wasm-${name}";
                value = mkWasmBuild name wasmChecks.${name};
              })
              (builtins.attrNames wasmChecks)
          ))
          // (builtins.listToAttrs (
            map
              (name: {
                name = "example-${name}";
                value = mkExamplePackage name;
              })
              exampleChecks
          ))
          // {
            wasm-cdk-common-tests = wasmTests;

            # PRs run the default unit suite once; alternate feature combinations
            # remain in the full matrix. PostgreSQL has a separate service job.
            pr-unit-tests = craneLib.mkCargoDerivation (
              commonCraneArgs
              // {
                pname = "cdk-pr-unit-tests";
                cargoArtifacts = ciDepsLayers.pr-unit-tests;
                buildPhaseCargoCommand = builtins.concatStringsSep "\n" prUnitTestCommands;
                doCheck = false;
                installPhaseCommand = "mkdir -p $out";
                doInstallCargoArtifacts = false;
              }
            );

            # Keep optional features and minimal package builds covered on PRs.
            # The full matrix already covers these configurations separately.
            pr-feature-tests = craneLib.mkCargoDerivation (
              commonCraneArgs
              // {
                pname = "cdk-pr-feature-tests";
                cargoArtifacts = ciDepsLayers.pr-feature-tests;
                buildPhaseCargoCommand = ''
                  ${builtins.concatStringsSep "\n" prFeatureTestCommands}
                  ${prFeatureCheckCommand}
                '';
                doCheck = false;
                installPhaseCommand = "mkdir -p $out";
                doInstallCargoArtifacts = false;
              }
            );

            # Workspace-wide all-targets clippy check
            workspace-clippy-all-targets = workspaceClippyAllTargets;

            # Doc tests
            doc-tests = docTests;

            # Strict docs check
            strict-docs = strictDocs;

            # FFI Python tests
            ffi-tests = ffiTests;
          }
          # Tests that need a live PostgreSQL server. The server runs inside the
          # build sandbox, whose private network namespace keeps its fixed port
          # from colliding with other builds; that isolation is Linux-only.
          // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
            postgres-tests = craneLib.mkCargoDerivation (
              commonCraneArgs
              // {
                pname = "cdk-postgres-tests";
                cargoArtifacts = ciDepsLayers.postgres-tests;
                nativeBuildInputs = commonCraneArgs.nativeBuildInputs ++ [
                  startPostgres
                  stopPostgres
                ];
                CDK_MINTD_DATABASE_URL = "postgresql://${postgresConf.pgUser}:${postgresConf.pgPassword}@localhost:${postgresConf.pgPort}/${postgresConf.pgDatabase}";
                buildPhaseCargoCommand = ''
                  cargo clippy --profile ci -p cdk-postgres -- -D warnings
                  start-postgres
                  cargo test --profile ci -p cdk-postgres -- --test-threads 8
                  cargo test --profile ci -p cdk-integration-tests --test signatory_rotation
                  # The replica suite needs a live server, so it is ignored by default.
                  cargo test --profile ci -p cdk-integration-tests --test replica_postgres -- --ignored
                  stop-postgres
                '';
                # Unsandboxed builds would otherwise leave the server running.
                failureHook = "stop-postgres || true";
                doCheck = false;
                installPhaseCommand = "mkdir -p $out";
                doInstallCargoArtifacts = false;
              }
            );
          };

        devShells =
          let
            # devShells
            msrv = pkgs.mkShell (
              {
                buildInputs = baseBuildInputs ++ [ msrv_toolchain ];
                inherit nativeBuildInputs;
              }
              // envVars
            );

            stable = pkgs.mkShell (
              {
                shellHook = commonShellHook + pgShellHook + redisShellHook;
                buildInputs = baseBuildInputs ++ [
                  stable_toolchain
                ];
                inherit nativeBuildInputs;

              }
              // envVars
            );

            regtest = pkgs.mkShell (
              {
                shellHook = commonShellHook + pgShellHook + redisShellHook;
                buildInputs =
                  baseBuildInputs
                  ++ regtestBuildInputs
                  ++ [
                    stable_toolchain
                  ]
                  ++ builtins.attrValues itestBinaries;
                inherit nativeBuildInputs;
              }
              // envVars
            );

            nightly = pkgs.mkShell (
              {
                shellHook = commonShellHook + pgShellHook;
                buildInputs = baseBuildInputs ++ [
                  nightly_toolchain
                ];
                inherit nativeBuildInputs;
              }
              // envVars
            );

            nightly-regtest = pkgs.mkShell (
              {
                shellHook = commonShellHook + pgShellHook;
                buildInputs =
                  baseBuildInputs
                  ++ regtestBuildInputs
                  ++ [
                    nightly_toolchain
                  ];
                inherit nativeBuildInputs;
              }
              // envVars
            );

            # Shell with Docker for integration tests
            integration = pkgs.mkShell (
              {
                shellHook = dockerShellHook + commonShellHook + pgShellHook;
                buildInputs =
                  baseBuildInputs
                  ++ regtestBuildInputs
                  ++ [
                    stable_toolchain
                    pkgs.docker-client
                    pkgs.python3
                  ]
                  ++ builtins.attrValues itestBinaries;
                inherit nativeBuildInputs;
              }
              // envVars
            );

            # Keep coverage tooling out of ordinary integration-test jobs.
            coverage = integration.overrideAttrs (old: {
              buildInputs = old.buildInputs ++ [ pkgs.cargo-llvm-cov ];
            });

            # Minimal shell for the Nutshell interoperability tests. CI supplies
            # the cached archive and mintd explicitly; local runs can use Cargo.
            nutshell = pkgs.mkShell (
              {
                shellHook = dockerShellHook + commonShellHook;
                buildInputs = baseBuildInputs ++ [
                  stable_toolchain
                  pkgs.docker-client
                ];
                inherit nativeBuildInputs;
              }
              // envVars
            );

            # Shell for FFI development (Python bindings)
            ffi = pkgs.mkShell (
              {
                shellHook =
                  commonShellHook
                  + pgShellHook
                  + ''
                    echo "FFI development shell"
                    echo "  just ffi-test        - Run Python FFI tests"
                    echo "  just ffi-dev-python  - Launch Python REPL with CDK FFI"
                    echo "  just binding-python  - Build the Python wheel"
                    echo "  just test-python     - Test the Python wheel"
                  '';
                buildInputs = baseBuildInputs ++ [
                  stable_toolchain
                  (pkgs.python3.withPackages (ps: [
                    ps.build
                    ps.pip
                    ps.pytest
                    ps.pytest-asyncio
                    ps.setuptools
                    ps.wheel
                  ]))
                ];
                inherit nativeBuildInputs;
              }
              // envVars
            );

            # Shell for bindings development (Dart + Swift + Kotlin + Go FFI)
            bindings = pkgs.mkShell (
              {
                shellHook = commonShellHook;
                buildInputs = baseBuildInputs ++ [
                  stable_toolchain
                  rustupShim
                  dartpkgs.default
                  pkgs.openssl
                  pkgs.jdk17
                  pkgs.go
                ];
                nativeBuildInputs = [
                  pkgs.pkg-config
                ];
                OPENSSL_DIR = "${pkgs.openssl.dev}";
                OPENSSL_LIB_DIR = "${pkgs.openssl.out}/lib";
                OPENSSL_INCLUDE_DIR = "${pkgs.openssl.dev}/include";
              }
              // envVars
            );

            # Shell for building Kotlin native libraries (Rust + Android NDK)
            kotlin-build =
              let
                pkgsAndroid = import nixpkgs {
                  inherit system;
                  config = {
                    android_sdk.accept_license = true;
                    allowUnfree = true;
                  };
                };
                androidComposition = pkgsAndroid.androidenv.composeAndroidPackages {
                  platformVersions = [ "34" ];
                  buildToolsVersions = [ "34.0.0" ];
                  includeNDK = true;
                  ndkVersions = [ "27.0.12077973" ];
                  includeEmulator = false;
                  includeSystemImages = false;
                };
                androidSdk = androidComposition.androidsdk;
                ndkHome = "${androidSdk}/libexec/android-sdk/ndk/27.0.12077973";
                toolchainBin = "${ndkHome}/toolchains/llvm/prebuilt/linux-x86_64/bin";
                androidRustFlags = "-C link-arg=-Wl,-z,max-page-size=16384 -C link-arg=-Wl,-z,common-page-size=16384";
                buildToolchain = pkgs.rust-bin.stable."1.100.1".default.override {
                  targets = [
                    "aarch64-linux-android"
                    "armv7-linux-androideabi"
                    "i686-linux-android"
                    "x86_64-linux-android"
                    "aarch64-apple-ios"
                    "aarch64-apple-darwin"
                  ];
                };
              in
              pkgs.mkShell {
                buildInputs = [
                  buildToolchain
                ];
                ANDROID_HOME = "${androidSdk}/libexec/android-sdk";
                ANDROID_NDK_HOME = ndkHome;
                CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER = "${toolchainBin}/aarch64-linux-android24-clang";
                CARGO_TARGET_ARMV7_LINUX_ANDROIDEABI_LINKER = "${toolchainBin}/armv7a-linux-androideabi24-clang";
                CARGO_TARGET_I686_LINUX_ANDROID_LINKER = "${toolchainBin}/i686-linux-android24-clang";
                CARGO_TARGET_X86_64_LINUX_ANDROID_LINKER = "${toolchainBin}/x86_64-linux-android24-clang";
                CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS = androidRustFlags;
                CARGO_TARGET_ARMV7_LINUX_ANDROIDEABI_RUSTFLAGS = androidRustFlags;
                CARGO_TARGET_I686_LINUX_ANDROID_RUSTFLAGS = androidRustFlags;
                CARGO_TARGET_X86_64_LINUX_ANDROID_RUSTFLAGS = androidRustFlags;
                CC_aarch64_linux_android = "${toolchainBin}/aarch64-linux-android24-clang";
                CC_armv7_linux_androideabi = "${toolchainBin}/armv7a-linux-androideabi24-clang";
                CC_i686_linux_android = "${toolchainBin}/i686-linux-android24-clang";
                CC_x86_64_linux_android = "${toolchainBin}/x86_64-linux-android24-clang";
                AR_aarch64_linux_android = "${toolchainBin}/llvm-ar";
                AR_armv7_linux_androideabi = "${toolchainBin}/llvm-ar";
                AR_i686_linux_android = "${toolchainBin}/llvm-ar";
                AR_x86_64_linux_android = "${toolchainBin}/llvm-ar";
              };

            # Shell for Kotlin publishing (JDK 17 + Android SDK for Gradle)
            kotlin-publish =
              let
                pkgsAndroid = import nixpkgs {
                  inherit system;
                  config = {
                    android_sdk.accept_license = true;
                    allowUnfree = true;
                  };
                };
                androidComposition = pkgsAndroid.androidenv.composeAndroidPackages {
                  platformVersions = [ "34" ];
                  buildToolsVersions = [ "34.0.0" ];
                  includeNDK = false;
                  includeEmulator = false;
                  includeSystemImages = false;
                };
              in
              pkgs.mkShell {
                buildInputs = [
                  pkgs.jdk17
                  androidComposition.androidsdk
                ];
                ANDROID_HOME = "${androidComposition.androidsdk}/libexec/android-sdk";
                JAVA_HOME = "${pkgs.jdk17}";
              };

          in
          {
            merge-tools = pkgs.mkShell {
              packages = [ pkgs.bash pkgs.git pkgs.jujutsu pkgs.openssh pkgs.python3 pkgs.just ];
            };
            inherit
              msrv
              stable
              regtest
              nightly
              nightly-regtest
              integration
              coverage
              nutshell
              ffi
              bindings
              kotlin-build
              kotlin-publish
              ;
            default = stable;
          };
      }
    );
}
