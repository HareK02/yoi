//! Operation use does not grant access to another Session or an unsubmitted file.
use crate::feature::permissions::{BuiltinPermissionDeclaration, BuiltinPermissionOperation};
pub(crate) const DECLARATION: BuiltinPermissionDeclaration = BuiltinPermissionDeclaration {
    feature: "attachments",
    namespace: "attachments",
    operations: &[BuiltinPermissionOperation {
        key: "attachments.read",
        description: "Read originals referenced by the current Worker's committed typed Session input. Session ownership and availability are checked on every use.",
        sets: &["implementer", "companion", "work-execution", "conversation"],
    }],
};
