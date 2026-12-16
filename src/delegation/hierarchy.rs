use crate::delegation::errors::PermissionError;

pub const MAX_SUB_DELEGATION_DEPTH: u32 = 2;

/// Validates that `sub_scope` is a strict bitmask subset of `parent_scope`.
pub fn validate_sub_delegation(parent_scope: u32, sub_scope: u32) -> Result<(), PermissionError> {
    if (parent_scope & sub_scope) != sub_scope {
        return Err(PermissionError::PrivilegeEscalationAttempt);
    }
    Ok(())
}

/// Validates both scope containment and sub-delegation depth (max depth: 2).
/// Returns the next depth (`current_depth + 1`) on success.
pub fn validate_sub_delegation_with_depth(
    parent_scope: u32,
    sub_scope: u32,
    current_depth: u32,
) -> Result<u32, PermissionError> {
    let next_depth = current_depth
        .checked_add(1)
        .ok_or(PermissionError::MaxDelegationDepthExceeded)?;
    if next_depth > MAX_SUB_DELEGATION_DEPTH {
        return Err(PermissionError::MaxDelegationDepthExceeded);
    }
    validate_sub_delegation(parent_scope, sub_scope)?;
    Ok(next_depth)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCOPE_READ: u32 = 0b0001;
    const SCOPE_TRANSFER: u32 = 0b0010;
    const SCOPE_ADMIN: u32 = 0b0100;

    #[test]
    fn allows_valid_subset_within_depth() {
        let parent = SCOPE_READ | SCOPE_TRANSFER;
        assert_eq!(validate_sub_delegation(parent, SCOPE_READ), Ok(()));
        assert_eq!(
            validate_sub_delegation_with_depth(parent, SCOPE_TRANSFER, 0),
            Ok(1)
        );
        assert_eq!(
            validate_sub_delegation_with_depth(parent, SCOPE_READ, 1),
            Ok(2)
        );
    }

    #[test]
    fn rejects_privilege_escalation_attempt() {
        let parent = SCOPE_READ | SCOPE_TRANSFER;
        assert_eq!(
            validate_sub_delegation(parent, SCOPE_READ | SCOPE_ADMIN),
            Err(PermissionError::PrivilegeEscalationAttempt)
        );
        assert_eq!(
            validate_sub_delegation_with_depth(parent, SCOPE_ADMIN, 0),
            Err(PermissionError::PrivilegeEscalationAttempt)
        );
    }

    #[test]
    fn rejects_exceeding_max_delegation_depth() {
        let parent = SCOPE_READ | SCOPE_TRANSFER;
        assert_eq!(
            validate_sub_delegation_with_depth(parent, SCOPE_READ, 2),
            Err(PermissionError::MaxDelegationDepthExceeded)
        );
    }
}
