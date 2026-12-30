//! Strong protocol identifier and revision newtypes for `harutal-host-proto`.

use newtype_uuid::{TypedUuid, TypedUuidKind, TypedUuidTag};
use serde::{Deserialize, Serialize};

/// Monotonic revision assigned to every loaded or committed `config.toml` snapshot.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct ConfigRevision(pub u64);

impl ConfigRevision {
    /// Returns the next monotonic revision number.
    #[must_use]
    pub const fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }

    /// Returns the raw numeric revision.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

/// Type-level marker for chunked blob upload identifiers.
#[expect(
    clippy::empty_enums,
    reason = "newtype-uuid marker types must be uninhabited"
)]
pub enum UploadIdKind {}

impl TypedUuidKind for UploadIdKind {
    fn tag() -> TypedUuidTag {
        const TAG: TypedUuidTag = TypedUuidTag::new("upload");
        TAG
    }
}

/// Host- or client-generated `UUIDv7` identifying one chunked blob upload.
pub type UploadId = TypedUuid<UploadIdKind>;

/// Type-level marker for configuration confirmation identifiers.
#[expect(
    clippy::empty_enums,
    reason = "newtype-uuid marker types must be uninhabited"
)]
pub enum ConfirmationIdKind {}

impl TypedUuidKind for ConfirmationIdKind {
    fn tag() -> TypedUuidTag {
        const TAG: TypedUuidTag = TypedUuidTag::new("confirm");
        TAG
    }
}

/// Host-generated `UUIDv7` identifying one pending configuration confirmation.
pub type ConfirmationId = TypedUuid<ConfirmationIdKind>;
