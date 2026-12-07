use soroban_sdk::contracterror;

#[contracterror]
#[derive(Debug, Eq, PartialEq)]
pub enum DelegationRegistryError {
    #[msg("Delegation registry is paused")]
    Paused,

    #[msg("Delegation is not found")]
    DelegationNotFound,

    #[msg("Delegation is already registered")]
    AlreadyRegistered,

    #[msg("Delegation is not registered")]
    NotRegistered,

    #[msg("Invalid delegation registry address")]
    InvalidAddress,

    #[msg("Invalid delegation registry owner")]
    InvalidOwner,

    #[msg("Invalid delegation registry key")]
    InvalidKey,

    #[msg("Invalid delegation registry nonce")]
    InvalidNonce,

    #[msg("Invalid delegation registry epoch")]
    InvalidEpoch,

    #[msg("Invalid delegation registry signature")]
    InvalidSignature,

    #[msg("Invalid delegation registry asset")]
    InvalidAsset,

    #[msg("Invalid delegation registry amount")]
    InvalidAmount,

    #[msg("Invalid delegation registry spend")]
    InvalidSpend,

    #[msg("Invalid delegation registry gas")]
    InvalidGas,

    #[msg("Invalid delegation registry keeper reward")]
    InvalidKeeperReward,

    #[msg("Invalid delegation registry rebate pool")]
    InvalidRebatePool,

    #[msg("Invalid delegation registry gas rebate")]
    InvalidGasRebate,

    #[msg("Invalid delegation registry sweep batch")]
    InvalidSweepBatch,

    #[msg("Invalid delegation registry sweep amount")]
    InvalidSweepAmount,

    #[msg("Invalid delegation registry sweep gas")]
    InvalidSweepGas,

    #[msg("Invalid delegation registry sweep keeper reward")]
    InvalidSweepKeeperReward,

    #[msg("Invalid delegation registry sweep rebate pool")]
    InvalidSweepRebatePool,

    #[msg("Invalid delegation registry sweep gas rebate")]
    InvalidSweepGasRebate,

    #[msg("Invalid delegation registry sweep batch size")]
    InvalidSweepBatchSize,

    #[msg("Invalid delegation registry sweep batch count")]
    InvalidSweepBatchCount,

    #[msg("Invalid delegation registry sweep amount")]
    InvalidSweepAmount,

    #[msg("Invalid delegation registry sweep gas")]
    InvalidSweepGas,

    #[msg("Invalid delegation registry sweep keeper reward")]
    InvalidSweepKeeperReward,

    #[msg("Invalid delegation registry sweep rebate pool")]
    InvalidSweepRebatePool,

    #[msg("Invalid delegation registry sweep gas rebate")]
    InvalidSweepGasRebate,

    #[msg("Invalid delegation registry sweep batch size")]
    InvalidSweepBatchSize,

    #[msg("Invalid delegation registry sweep batch count")]
    InvalidSweepBatchCount,

    #[msg("Invalid delegation registry sweep amount")]
    InvalidSweepAmount,

    #[msg("Invalid delegation registry sweep gas")]
    InvalidSweepGas,

    #[msg("Invalid delegation registry sweep keeper reward")]
    InvalidSweepKeeperReward,

    #[msg("Invalid delegation registry sweep rebate pool")]
    InvalidSweepRebatePool,

    #[msg("Invalid delegation registry sweep gas rebate")]
    InvalidSweepGasRebate,

    #[msg("Invalid delegation registry sweep batch size")]
    InvalidSweepBatchSize,

    #[msg("Invalid delegation registry sweep batch count")]
    InvalidSweepBatchCount,

    #[msg("Invalid delegation registry sweep amount")]
    InvalidSweepAmount,

    #[msg("Invalid delegation registry sweep gas")]
    InvalidSweepGas,

    #[msg("Invalid delegation registry sweep keeper reward")]
    InvalidSweepKeeperReward,

    #[msg("Invalid delegation registry sweep rebate pool")]
    InvalidSweepRebatePool,

    #[msg("Invalid delegation registry sweep gas rebate")]
    InvalidSweepGasRebate,

    #[msg("Invalid delegation registry sweep batch size")]
    InvalidSweepBatchSize,

    #[msg("Invalid delegation registry sweep batch count")]
    InvalidSweepBatchCount,

    #[msg("Invalid delegation registry sweep amount")]
    InvalidS

## Review the existing implementation and understand the problem to be solved.

# Micro-task 1: Review Existing Implementation and Problem Understanding

## Existing Implementation

The existing implementation uses `panic!` to handle errors in the DelegationRegistry contract. This approach is not ideal as it can lead to unexpected behavior and make the code harder to debug.

## Problem to be Solved

The problem to be solved is to replace the `panic!` approach with a more robust error handling mechanism using a typed contract error enum.

## Local Deliverable Artifact

### DelegationRegistryError Enum

```rust
#[derive(Debug, PartialEq, Eq)]
enum DelegationRegistryError {
    InvalidDelegationAddress,
    InvalidDelegateAddress,
    InvalidTokenAddress,
    // Add more error variants as needed
}
