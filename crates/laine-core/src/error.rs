use std::path::PathBuf;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum LaineError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("Failed to parse configuration: {}", toml_position(.0))]
    ConfigParse(#[from] toml::de::Error),

    #[error("Invalid configuration: {0}")]
    ConfigInvalid(String),

    #[error("Git command failed ({command}): {message}")]
    Git { command: String, message: String },

    #[error("Failed to parse OpenAPI specification: {0}")]
    OpenApiParse(String),

    #[error("Cache error: {0}")]
    Cache(String),
}

pub type Result<T> = std::result::Result<T, LaineError>;

// The TOML parser's message quotes the offending line, which may hold secrets, so only the
// position it reports is shown.
fn toml_position(error: &toml::de::Error) -> String {
    let text = error.to_string();
    match text.lines().next() {
        Some(line) if line.starts_with("TOML parse error at line ") => line.to_owned(),
        _ => "invalid TOML".to_owned(),
    }
}
