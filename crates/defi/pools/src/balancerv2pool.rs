use alloy::primitives::{Address, Bytes, FixedBytes, I256, U256};
use alloy::providers::{Network, Provider};
use alloy::sol_types::SolCall;
use eyre::Result;
use kabu_defi_abi::balancer::IBalancerV2Pool::IBalancerV2PoolInstance;
use kabu_defi_abi::balancer::IVault;
use kabu_defi_abi::balancer::IVault::IVaultInstance;
use kabu_defi_address_book::BalancerV2Address;
use alloy_evm::EvmEnv;
use kabu_evm_db::KabuDBError;
use kabu_evm_utils::evm_call;
use kabu_types_market::{
    Pool, PoolAbiEncoder, PoolClass, PoolError, PoolId, PoolProtocol, PreswapRequirement, RequiredState, SwapDirection,
};
use revm::DatabaseRef;
use std::any::Any;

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

impl BalancerV2Pool {
    /// Build the state that must be preloaded to simulate swaps. Adding a representative
    /// `queryBatchSwap` per direction lets the prestate tracer capture all Vault + pool
    /// storage (weights/amp/scaling) and any rate providers those calls touch.
    fn build_required_state(&self) -> Result<RequiredState> {
        let mut state = RequiredState::new();

        // Captures the Vault storage holding this pool's token balances.
        state.add_call(self.vault, IVault::getPoolTokensCall { poolId: self.pool_id }.abi_encode());

        for i in 0..self.tokens.len() {
            for j in 0..self.tokens.len() {
                if i == j {
                    continue;
                }
                let amount = self.balances.get(i).copied().unwrap_or(U256::ZERO) / U256::from(100);
                if amount.is_zero() {
                    continue;
                }
                let data =
                    build_query_batch_swap_calldata(self.pool_id, IVault::SwapKind::GIVEN_IN, self.tokens[i], self.tokens[j], amount);
                state.add_call(self.vault, data);
            }
        }
        Ok(state)
    }
}

impl Pool for BalancerV2Pool {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn get_class(&self) -> PoolClass {
        PoolClass::BalancerV2
    }
    fn get_protocol(&self) -> PoolProtocol {
        PoolProtocol::BalancerV2
    }
    fn get_address(&self) -> PoolId {
        PoolId::Address(self.pool_address)
    }
    fn get_pool_id(&self) -> PoolId {
        PoolId::Address(self.pool_address)
    }
    fn get_fee(&self) -> U256 {
        self.fee
    }
    fn get_tokens(&self) -> Vec<Address> {
        self.tokens.clone()
    }

    fn get_swap_directions(&self) -> Vec<SwapDirection> {
        let mut ret = Vec::new();
        for i in 0..self.tokens.len() {
            for j in 0..self.tokens.len() {
                if i != j {
                    ret.push((self.tokens[i], self.tokens[j]).into());
                }
            }
        }
        ret
    }

    fn calculate_out_amount(
        &self,
        db: &dyn DatabaseRef<Error = KabuDBError>,
        evm_env: &EvmEnv,
        token_address_from: &Address,
        token_address_to: &Address,
        in_amount: U256,
    ) -> Result<(U256, u64), PoolError> {
        let call_data =
            build_query_batch_swap_calldata(self.pool_id, IVault::SwapKind::GIVEN_IN, *token_address_from, *token_address_to, in_amount);
        let (value, gas_used, _) = evm_call(db, evm_env.clone(), self.vault, call_data)?;
        let deltas = IVault::queryBatchSwapCall::abi_decode_returns(&value)
            .map_err(|e| PoolError::AbiDecodingError { method: "queryBatchSwap", source: e })?;
        let out = out_amount_from_deltas(&deltas)?;
        if out.is_zero() {
            return Err(PoolError::InvalidInput { reason: "out amount is zero" });
        }
        Ok((out, gas_used))
    }

    fn calculate_in_amount(
        &self,
        db: &dyn DatabaseRef<Error = KabuDBError>,
        evm_env: &EvmEnv,
        token_address_from: &Address,
        token_address_to: &Address,
        out_amount: U256,
    ) -> Result<(U256, u64), PoolError> {
        let call_data =
            build_query_batch_swap_calldata(self.pool_id, IVault::SwapKind::GIVEN_OUT, *token_address_from, *token_address_to, out_amount);
        let (value, gas_used, _) = evm_call(db, evm_env.clone(), self.vault, call_data)?;
        let deltas = IVault::queryBatchSwapCall::abi_decode_returns(&value)
            .map_err(|e| PoolError::AbiDecodingError { method: "queryBatchSwap", source: e })?;
        let amount_in = in_amount_from_deltas(&deltas)?;
        if amount_in.is_zero() {
            return Err(PoolError::InvalidInput { reason: "in amount is zero" });
        }
        Ok((amount_in, gas_used))
    }

    fn can_flash_swap(&self) -> bool {
        false
    }
    fn can_calculate_in_amount(&self) -> bool {
        true
    }
    fn get_abi_encoder(&self) -> Option<&dyn PoolAbiEncoder> {
        None // Phase 2: execution encoder
    }
    fn get_read_only_cell_vec(&self) -> Vec<U256> {
        Vec::new()
    }
    fn get_state_required(&self) -> Result<RequiredState> {
        self.build_required_state()
    }
    fn is_native(&self) -> bool {
        false
    }
    fn preswap_requirement(&self) -> PreswapRequirement {
        PreswapRequirement::Allowance
    }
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

    // Fork integration test (requires an archive node in MAINNET_WS). Run with:
    //   cargo test -p kabu-defi-pools balancerv2pool::tests::test_balancer_v2_pool -- --ignored --nocapture
    #[ignore]
    #[tokio::test]
    async fn test_balancer_v2_pool() -> eyre::Result<()> {
        use crate::BalancerV2Pool;
        use alloy_evm::EvmEnv;
        use kabu_evm_db::KabuDBType;
        use kabu_node_debug_provider::AnvilDebugProviderFactory;
        use kabu_types_market::{MarketState, Pool, RequiredStateReader};
        use revm::database::CacheDB;

        let _ = env_logger::try_init();
        dotenvy::from_filename(".env.test").ok();
        let node_url = std::env::var("MAINNET_WS")?;
        let block: u64 = 20045799;

        let client = AnvilDebugProviderFactory::from_node_on_block(node_url, block).await?;
        // 80/20 BAL/WETH weighted pool.
        let pool_address = address!("5c6Ee304399DBdB9C8Ef030aB642B10820DB8F56");

        let pool = BalancerV2Pool::fetch_pool_data(client.clone(), pool_address).await?;
        assert!(pool.tokens.len() >= 2, "expected at least 2 tokens");

        let mut market_state = MarketState::new(KabuDBType::new());
        let required = pool.get_state_required()?;
        let update = RequiredStateReader::fetch_calls_and_slots(client.clone(), required, Some(block)).await?;
        market_state.state_db.apply_geth_update(update);

        let cache_db = CacheDB::new(market_state.state_db.clone());
        let tokens = pool.tokens.clone();
        let balances = pool.balances.clone();

        let in_amount = balances[0] / U256::from(1000);
        let (out_amount, gas_used) = pool.calculate_out_amount(&cache_db, &EvmEnv::default(), &tokens[0], &tokens[1], in_amount)?;
        assert_ne!(out_amount, U256::ZERO);
        assert!(gas_used > 0);

        // GIVEN_OUT round-trip: asking to receive `out_amount` should require a non-zero input.
        let (in_again, _) = pool.calculate_in_amount(&cache_db, &EvmEnv::default(), &tokens[0], &tokens[1], out_amount)?;
        assert_ne!(in_again, U256::ZERO);
        Ok(())
    }
}
