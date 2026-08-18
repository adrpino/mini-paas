use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};

#[derive(Debug)]
pub struct AppError(pub String);

impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

// How we convert our internal errors into HTTP responses for the user
impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("PaaS Error: {}", self.0),
        )
            .into_response()
    }
}

// Automatically convert reqwest errors (from proxying) into AppErrors
impl From<reqwest::Error> for AppError {
    fn from(err: reqwest::Error) -> Self {
        AppError(format!("Failed to proxy request: {}", err))
    }
}

// Automatically convert bollard errors (from Docker) into AppErrors
impl From<bollard::errors::Error> for AppError {
    fn from(err: bollard::errors::Error) -> Self {
        AppError(format!("Docker Engine Error: {}", err))
    }
}
