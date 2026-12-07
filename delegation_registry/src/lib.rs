use crate::error::{ContractError, Error};
use crate::types::{Delegation, DelegationId};

// ...

impl DelegationRegistry {
    // ...

    pub fn add_delegation(&mut self, delegation: Delegation) -> Result<(), Error> {
        if self.delegations.contains_key(&delegation.id) {
            return Err(ContractError::DelegationAlreadyExists);
        }

        self.delegations.insert(delegation.id.clone(), delegation);
        Ok(())
    }

    // ...
}

// Define a new error variant for DelegationAlreadyExists
enum Error {
    // ...
    DelegationAlreadyExists,
}

// Define a new contract error enum
enum ContractError {
    // ...
    DelegationAlreadyExists,
}
