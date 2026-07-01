use alloy::primitives::{Address, Bytes, FixedBytes, I256, U256};
use alloy::providers::{Network, Provider};
use alloy::sol_types::SolCall;
use eyre::Result;
use kabu_defi_abi::balancer::IBalancerV2Pool::IBalancerV2PoolInstance;
use kabu_defi_abi::balancer::IVault;
use kabu_defi_abi::balancer::IVault::IVaultInstance;
use kabu_defi_address_book::BalancerV2Address;
use kabu_types_market::PoolError;

/// A Balancer V2 pool. All pools are custodied by the singleton Vault, so the swap
/// target is always the Vault and the pool is identified by its `bytes32` poolId.
#[derive(Clone)]
pub struct BalancerV2Pool {
    vault: Address,
    pool_address: Address,
    pool_id: FixedBytes<32>,
    tokens: Vec<Address>,
    balances: Vec<U256>,
    fee: U256,
}

impl BalancerV2Pool {
    pub fn new(pool_address: Address, pool_id: FixedBytes<32>, tokens: Vec<Address>, balances: Vec<U256>, fee: U256) -> Self {
        Self { vault: BalancerV2Address::VAULT, pool_address, pool_id, tokens, balances, fee }
    }

    /// Read pool metadata from chain: poolId + fee from the pool, tokens + balances from the Vault.
    pub async fn fetch_pool_data<N: Network, P: Provider<N> + Send + Sync + Clone + 'static>(
        client: P,
        pool_address: Address,
    ) -> Result<Self> {
        let vault = BalancerV2Address::VAULT;
        let pool_contract = IBalancerV2PoolInstance::new(pool_address, client.clone());
        let vault_contract = IVaultInstance::new(vault, client.clone());

        let pool_id = pool_contract.getPoolId().call().await?;
        let pool_tokens = vault_contract.getPoolTokens(pool_id).call().await?;
        // Some pool types don't expose getSwapFeePercentage; queryBatchSwap already accounts for fees.
        let fee = pool_contract.getSwapFeePercentage().call().await.unwrap_or(U256::ZERO);

        Ok(Self { vault, pool_address, pool_id, tokens: pool_tokens.tokens, balances: pool_tokens.balances, fee })
    }
}

/// Build calldata for `Vault.queryBatchSwap` of a single hop `asset_in -> asset_out`
/// through `pool_id`. `assets` is always `[asset_in, asset_out]` so index 0 is in, 1 is out.
pub(crate) fn build_query_batch_swap_calldata(
    pool_id: FixedBytes<32>,
    kind: IVault::SwapKind,
    asset_in: Address,
    asset_out: Address,
    amount: U256,
) -> Vec<u8> {
    let step = IVault::BatchSwapStep {
        poolId: pool_id,
        assetInIndex: U256::from(0),
        assetOutIndex: U256::from(1),
        amount,
        userData: Bytes::new(),
    };
    let funds = IVault::FundManagement {
        sender: Address::ZERO,
        fromInternalBalance: false,
        recipient: Address::ZERO,
        toInternalBalance: false,
    };
    IVault::queryBatchSwapCall { kind, swaps: vec![step], assets: vec![asset_in, asset_out], funds }.abi_encode()
}

/// GIVEN_IN: out amount is the magnitude of the negative delta on the out asset (index 1).
pub(crate) fn out_amount_from_deltas(deltas: &[I256]) -> Result<U256, PoolError> {
    let d = deltas.get(1).ok_or(PoolError::InvalidInput { reason: "missing out delta" })?;
    if *d >= I256::ZERO {
        return Err(PoolError::InvalidInput { reason: "out delta not negative" });
    }
    Ok(d.unsigned_abs())
}

/// GIVEN_OUT: in amount is the magnitude of the positive delta on the in asset (index 0).
pub(crate) fn in_amount_from_deltas(deltas: &[I256]) -> Result<U256, PoolError> {
    let d = deltas.first().ok_or(PoolError::InvalidInput { reason: "missing in delta" })?;
    if *d <= I256::ZERO {
        return Err(PoolError::InvalidInput { reason: "in delta not positive" });
    }
    Ok(d.unsigned_abs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    #[test]
    fn test_query_calldata_selector_and_roundtrip() {
        let pool_id = FixedBytes::<32>::ZERO;
        let a = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"); // WETH
        let b = address!("ba100000625a3754423978a60c9317c58a424e3D"); // BAL
        let data = build_query_batch_swap_calldata(pool_id, IVault::SwapKind::GIVEN_IN, a, b, U256::from(1000u64));

        // selector matches the generated call
        assert_eq!(&data[0..4], IVault::queryBatchSwapCall::SELECTOR.as_slice());

        // decodes back to the same arguments
        let decoded = IVault::queryBatchSwapCall::abi_decode(&data).unwrap();
        assert_eq!(decoded.assets, vec![a, b]);
        assert_eq!(decoded.swaps.len(), 1);
        assert_eq!(decoded.swaps[0].amount, U256::from(1000u64));
        assert_eq!(decoded.swaps[0].assetInIndex, U256::from(0));
        assert_eq!(decoded.swaps[0].assetOutIndex, U256::from(1));
    }

    #[test]
    fn test_delta_decoding() {
        let in_delta = I256::try_from(1000i64).unwrap();
        let out_delta = I256::try_from(-950i64).unwrap();
        let deltas = vec![in_delta, out_delta];
        assert_eq!(out_amount_from_deltas(&deltas).unwrap(), U256::from(950u64));
        assert_eq!(in_amount_from_deltas(&deltas).unwrap(), U256::from(1000u64));
        // wrong sign is rejected
        assert!(out_amount_from_deltas(&[out_delta, in_delta]).is_err());
    }
}
