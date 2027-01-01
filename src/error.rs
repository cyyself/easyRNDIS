use std::fmt;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    Usb(String),
    Rndis(String),
    Net(String),
    Io(std::io::Error),
    Permission(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usb(msg) => write!(f, "USB error: {msg}"),
            Self::Rndis(msg) => write!(f, "RNDIS protocol error: {msg}"),
            Self::Net(msg) => write!(f, "network interface error: {msg}"),
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Permission(msg) => write!(f, "permission denied: {msg}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}
