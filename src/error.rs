//! Failures, as the C# server's exception types: a tool error with a code (McpToolException and its kinds),
//! a local file failure, an unexpected response, or anything else.

use std::fmt;

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    /// McpToolException.
    Plain,
    /// NotSentException: refused before anything was sent.
    NotSent,
    /// EpicorException: Epicor answered with an HTTP error.
    Epicor { status: u16 },
    /// ProductRefusedException (Inlay) or FerryRefusedException (ferry = true): the product refused; nothing changed.
    Refused { ferry: bool },
    /// ProductUncertainException: the product answered and cannot tell whether the change happened.
    Uncertain { product: String, product_message: String, next: String },
    /// The product ran the request, but the file that holds its result could not be read. transient: reading it can
    /// succeed later without any change here.
    ResultFile { transient: bool },
}

/// Starts what a failed download says about its snapshot, after the failure itself.
pub const CLEANUP_PENDING: &str = " Snapshot cleanup is pending: ";

#[derive(Clone, Debug, PartialEq)]
pub struct ToolError {
    pub code: String,
    pub message: String,
    pub kind: Kind,
}

impl ToolError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        ToolError { code: code.to_string(), message: message.into(), kind: Kind::Plain }
    }

    pub fn not_sent(code: &str, message: impl Into<String>) -> Self {
        ToolError { code: code.to_string(), message: message.into(), kind: Kind::NotSent }
    }

    pub fn epicor(status: u16, message: String) -> Self {
        let code = match status {
            401 => "UNAUTHORIZED".to_string(),
            403 => "FORBIDDEN".to_string(),
            404 => "NOT_FOUND".to_string(),
            other => format!("EPICOR_HTTP_{other}"),
        };
        ToolError { code, message, kind: Kind::Epicor { status } }
    }

    pub fn refused(code: &str, message: impl Into<String>, ferry: bool) -> Self {
        ToolError { code: code.to_string(), message: message.into(), kind: Kind::Refused { ferry } }
    }

    pub fn uncertain(product: &str, code: &str, product_message: &str, next: &str) -> Self {
        ToolError {
            code: code.to_string(),
            message: format!("{product} answered and reported the outcome as uncertain: {product_message} {next}"),
            kind: Kind::Uncertain { product: product.to_string(), product_message: product_message.to_string(), next: next.to_string() },
        }
    }

    /// ProductUncertainException.WithDetail.
    pub fn with_detail(&self, detail: &str) -> Self {
        match &self.kind {
            Kind::Uncertain { product, product_message, next } => {
                ToolError::uncertain(product, &self.code, &format!("{product_message}{detail}"), next)
            }
            _ => self.clone(),
        }
    }

    /// EpicorException.Transient.
    pub fn transient(&self) -> bool {
        matches!(self.kind, Kind::Epicor { status: 408 | 429 | 502 | 503 | 504 } | Kind::ResultFile { transient: true })
    }

    pub fn is_refused(&self) -> bool {
        matches!(self.kind, Kind::Refused { .. })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Fault {
    Tool(ToolError),
    /// IOException or UnauthorizedAccessException: the tool boundary reports LOCAL_FILE.
    LocalFile(String),
    /// InvalidOperationException, FormatException, JsonException or HttpRequestException: UNEXPECTED_RESPONSE.
    Unexpected(String),
    /// Any other exception: the caller sees only that the tool failed.
    Other(String),
    /// The caller canceled the request.
    Canceled,
}

impl Fault {
    /// Exception.Message.
    pub fn message(&self) -> String {
        match self {
            Fault::Tool(error) => error.message.clone(),
            Fault::LocalFile(message) | Fault::Unexpected(message) | Fault::Other(message) => message.clone(),
            Fault::Canceled => "The operation was canceled.".to_string(),
        }
    }

    /// The .NET exception type 1.0.1 raised for this failure, as `check` and the setup commands name it.
    pub fn type_name(&self) -> &'static str {
        match self {
            Fault::Tool(_) => "McpToolException",
            Fault::LocalFile(_) => "IOException",
            Fault::Unexpected(_) => "InvalidOperationException",
            Fault::Canceled => "OperationCanceledException",
            Fault::Other(message) if message.starts_with("Object reference not set") => "NullReferenceException",
            Fault::Other(message) if message.starts_with("Unable to cast object") => "InvalidCastException",
            Fault::Other(message) if message.starts_with("An error occurred trying to start process") => "Win32Exception",
            Fault::Other(message) if message.contains("(Parameter '") => "ArgumentException",
            Fault::Other(_) => "Exception",
        }
    }

    pub fn tool(code: &str, message: impl Into<String>) -> Fault {
        Fault::Tool(ToolError::new(code, message))
    }

    /// A failure to open a named file, worded as .NET words it.
    pub fn file(path: &std::path::Path, error: &std::io::Error) -> Fault {
        let path = path.to_string_lossy();
        Fault::LocalFile(match error.raw_os_error() {
            Some(2) => format!("Could not find file '{path}'."),
            Some(3) => format!("Could not find a part of the path '{path}'."),
            Some(5) => format!("Access to the path '{path}' is denied."),
            Some(32) => format!("The process cannot access the file '{path}' because it is being used by another process."),
            _ => io_message(error),
        })
    }

    pub fn io(error: &std::io::Error) -> Fault {
        Fault::LocalFile(io_message(error))
    }
}

impl From<ToolError> for Fault {
    fn from(error: ToolError) -> Self {
        Fault::Tool(error)
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Fault::Tool(error) => write!(f, "{}: {}", error.code, error.message),
            other => write!(f, "{}", other.message()),
        }
    }
}


/// Runs work and returns None if it panicked, so a fault in this program fails one request as an exception did in
/// 1.0.1, instead of leaving the request unanswered or a change without an outcome.
pub async fn caught<T>(work: impl Future<Output = T>) -> Option<T> {
    let mut work = std::pin::pin!(work);
    std::future::poll_fn(|context| {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work.as_mut().poll(context))) {
            Ok(std::task::Poll::Pending) => std::task::Poll::Pending,
            Ok(std::task::Poll::Ready(value)) => std::task::Poll::Ready(Some(value)),
            // The future is not polled again after this.
            Err(_) => std::task::Poll::Ready(None),
        }
    })
    .await
}

/// Text for a local file error, worded like the .NET messages for the common cases.
pub fn io_message(error: &std::io::Error) -> String {
    let text = error.to_string();
    // Rust appends " (os error N)"; .NET does not.
    match text.rfind(" (os error ") {
        Some(at) if text.ends_with(')') => text[..at].to_string(),
        _ => text,
    }
}
