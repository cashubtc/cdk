use std::fmt;
use std::path::PathBuf;

use cdk_sql_common::value::Value;

use crate::sqlcipher_key::SqlcipherKey;

/// The config needed to create a new SQLite connection.
#[derive(Clone)]
pub struct Config {
    pub(crate) path: Option<String>,
    pub(crate) password: Option<SqlcipherKey>,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("path", &self.path)
            .field("password", &self.password)
            .finish()
    }
}

impl From<PathBuf> for Config {
    fn from(path: PathBuf) -> Self {
        path.to_str().unwrap_or_default().into()
    }
}

impl From<(PathBuf, SqlcipherKey)> for Config {
    fn from((path, password): (PathBuf, SqlcipherKey)) -> Self {
        (path.to_str().unwrap_or_default(), password).into()
    }
}

impl From<&PathBuf> for Config {
    fn from(path: &PathBuf) -> Self {
        path.to_str().unwrap_or_default().into()
    }
}

impl From<&str> for Config {
    fn from(path: &str) -> Self {
        if path.contains(":memory:") {
            Config {
                path: None,
                password: None,
            }
        } else {
            Config {
                path: Some(path.to_owned()),
                password: None,
            }
        }
    }
}

impl From<(&str, SqlcipherKey)> for Config {
    fn from((path, password): (&str, SqlcipherKey)) -> Self {
        let mut config = Self::from(path);
        config.password = Some(password);
        config
    }
}

/// Convert `cdk_sql_common::value::Value` to a SQLite value.
#[inline(always)]
pub fn to_sqlite(v: Value) -> sqlite_thin::types::Value {
    match v {
        Value::Blob(blob) => sqlite_thin::types::Value::Blob(blob),
        Value::Integer(i) => sqlite_thin::types::Value::Integer(i),
        Value::Null => sqlite_thin::types::Value::Null,
        Value::Text(t) => sqlite_thin::types::Value::Text(t),
        Value::Real(r) => sqlite_thin::types::Value::Real(r),
    }
}

/// Convert a SQLite value to `cdk_sql_common::value::Value`.
#[inline(always)]
pub fn from_sqlite(v: sqlite_thin::types::Value) -> Value {
    match v {
        sqlite_thin::types::Value::Blob(blob) => Value::Blob(blob),
        sqlite_thin::types::Value::Integer(i) => Value::Integer(i),
        sqlite_thin::types::Value::Null => Value::Null,
        sqlite_thin::types::Value::Text(t) => Value::Text(t),
        sqlite_thin::types::Value::Real(r) => Value::Real(r),
    }
}

#[cfg(test)]
mod tests {
    use super::Config;

    #[test]
    fn config_debug_redacts_sqlcipher_password() {
        let secret = "sqlcipher-password-secret";
        let config = Config::from(("wallet.sqlite", secret.parse().expect("non-empty key")));

        let debug = format!("{config:?}");

        assert!(debug.contains("wallet.sqlite"));
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains(secret));
    }
}
