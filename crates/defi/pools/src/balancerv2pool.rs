use alloy::primitives::{Address, Bytes, FixedBytes, U256};
use alloy::sol_types::SolCall;
use kabu_defi_abi::balancer::IVault;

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
}
