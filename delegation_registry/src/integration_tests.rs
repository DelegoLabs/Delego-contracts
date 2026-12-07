#[cfg(test)]
mod integration_tests {
    use super::*;

    #[test]
    fn test_add_delegation() {
        let mut registry = DelegationRegistry::default();
        let delegation = Delegation::new(DelegationId::new(1), 10);
        registry.add_delegation(delegation.clone()).unwrap();

        let delegation_id = delegation.id.clone();
        assert!(registry.delegations.contains_key(&delegation_id));
    }

    #[test]
    #[should_panic]
    fn test_add_delegation_already_exists() {
        let mut registry = DelegationRegistry::default();
        let delegation = Delegation::new(DelegationId::new(1), 10);
        registry.add_delegation(delegation.clone()).unwrap();
        registry.add_delegation(delegation.clone()).unwrap();
    }
}
