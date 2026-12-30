use std::fmt;
use std::io::ErrorKind;

use tiletopia_core::tiling_progress::TilingStopped;
use tiletopia_ingest::IngestError;

use crate::AssetStatus;

#[derive(Debug, Clone)]
pub(crate) enum AssetFailure {
    UploadedData(String),
    Server(String),
    StorageFull(String),
    Cancelled,
}

impl AssetFailure {
    pub(crate) fn asset_status(&self) -> AssetStatus {
        match self {
            Self::UploadedData(_) => AssetStatus::DataError,
            Self::Server(_) | Self::StorageFull(_) | Self::Cancelled => AssetStatus::Error,
        }
    }

    pub(crate) fn prefixed(self, prefix: impl fmt::Display) -> Self {
        match self {
            Self::UploadedData(reason) => Self::UploadedData(format!("{prefix}: {reason}")),
            Self::Server(reason) => Self::Server(format!("{prefix}: {reason}")),
            Self::StorageFull(reason) => Self::StorageFull(reason),
            Self::Cancelled => Self::Cancelled,
        }
    }
}

impl fmt::Display for AssetFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::UploadedData(reason) | Self::Server(reason) | Self::StorageFull(reason) => {
                formatter.write_str(reason)
            }
            Self::Cancelled => formatter.write_str("the job was cancelled"),
        }
    }
}

impl From<String> for AssetFailure {
    fn from(reason: String) -> Self {
        Self::Server(reason)
    }
}

fn is_unreadable_content(kind: ErrorKind) -> bool {
    // flate2 reports a corrupt deflate stream as InvalidInput
    matches!(
        kind,
        ErrorKind::InvalidData | ErrorKind::InvalidInput | ErrorKind::UnexpectedEof
    )
}

impl From<std::io::Error> for AssetFailure {
    fn from(error: std::io::Error) -> Self {
        if is_unreadable_content(error.kind()) {
            Self::UploadedData(error.to_string())
        } else {
            Self::Server(error.to_string())
        }
    }
}

// the job queue records a stopped tiler as cancelled whatever its error says
impl From<TilingStopped> for AssetFailure {
    fn from(_stopped: TilingStopped) -> Self {
        Self::Cancelled
    }
}

impl From<IngestError> for AssetFailure {
    fn from(error: IngestError) -> Self {
        match &error {
            IngestError::Io(io_error) if !is_unreadable_content(io_error.kind()) => {
                Self::Server(error.to_string())
            }
            _ => Self::UploadedData(error.to_string()),
        }
    }
}
