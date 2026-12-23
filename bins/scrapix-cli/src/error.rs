use std::fmt;

pub const EXIT_SUCCESS: i32 = 0;
pub const EXIT_ERROR: i32 = 1;
pub const EXIT_AUTH_ERROR: i32 = 2;
pub const EXIT_VALIDATION_ERROR: i32 = 3;

/// An error with an exit code of its own. Any other error exits with
/// `EXIT_ERROR`, whatever its text says.
#[derive(Debug)]
pub struct CodedError {
    exit_code: i32,
    message: String,
}

impl CodedError {
    pub fn auth(message: impl Into<String>) -> Self {
        Self {
            exit_code: EXIT_AUTH_ERROR,
            message: message.into(),
        }
    }

    pub fn validation(message: impl Into<String>) -> Self {
        Self {
            exit_code: EXIT_VALIDATION_ERROR,
            message: message.into(),
        }
    }
}

impl fmt::Display for CodedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CodedError {}

pub fn exit_code(error: &anyhow::Error) -> i32 {
    error
        .downcast_ref::<CodedError>()
        .map_or(EXIT_ERROR, |e| e.exit_code)
}
