//! OP-backed EVM construction with Arcology call hooks installed in its precompile provider.
//!
//! The OP factory remains responsible for constructing the EVM and selecting its native
//! precompiles. Arcology only validates its addresses and installs its router beside them.

use super::super::{
    ApiAddress, ArcologyPrecompiles, CallRouter, PrecompileCollisionError, Recorder,
    RecorderOutput, Uuids,
};
use super::{
    backend::{
        BaseEvm, BaseFactory, PostExecEvm, PostExecEvmFactoryHooks, PostExecExecutedTx,
        PostExecTxContext,
    },
    transaction::ArcologyTx,
};
use alloy_evm::{
    Database, Evm, EvmEnv, EvmFactory,
    precompiles::{Precompile, PrecompilesMap},
    revm::{
        Inspector,
        context::{CfgEnv, DBErrorMarker},
        context_interface::result::ResultAndState,
        inspector::NoOpInspector,
        precompile::Precompiles,
    },
};

use alloy_op_evm::block::OpTxEnv;
use alloy_primitives::{Address, Bytes, keccak256};

/// Arcology EVM wrapper.
///
/// Its OP EVM is deliberately private so callers only depend on the
/// Arcology surface.
#[allow(missing_debug_implementations)]
pub struct ArcologyEvm<DB: Database, I> {
    // Keep the backend implementation private while exposing Alloy's standard Evm interface.
    base_evm: BaseEvm<DB, I>,
}

/// Execution-phase control for the hooks.
impl<DB, I> ArcologyEvm<DB, I>
where
    DB: Database,
    I: Inspector<<BaseFactory as EvmFactory>::Context<DB>>,
{
    /// Sets whether the next transaction may run join phases: false only for a planned trigger.
    pub fn set_in_join_phase(&mut self, in_join_phase: bool) {
        self.base_evm.precompiles_mut().in_join_phase = in_join_phase;
    }
}

/// Read collection from both the inspector and the hooks.
impl<DB: Database> ArcologyEvm<DB, Recorder> {
    /// Starts read collection for a transaction, clearing both capture locations.
    pub fn reset_reads(&mut self, id: u64) {
        let (_, insepctor_records, precompiles) = self.base_evm.components_mut();
        insepctor_records.reset(id);
        precompiles.api_reads.reset(id);
    }

    /// Combines native API and opcode operations under the current transaction ID.
    pub fn drain_recorder(&mut self) -> RecorderOutput {
        let (_, insepctor_records, precompiles) = self.base_evm.components_mut();
        insepctor_records.merge_reads(&mut precompiles.api_reads);
        insepctor_records.drain()
    }
}

/// Delegates the Alloy EVM interface to the fully configured OP EVM.
impl<DB, I> Evm for ArcologyEvm<DB, I>
where
    DB: Database,
    I: Inspector<<BaseFactory as EvmFactory>::Context<DB>>,
{
    type DB = DB;
    type Tx = ArcologyTx;
    type Error = <BaseFactory as EvmFactory>::Error<DB::Error>;
    type HaltReason = <BaseFactory as EvmFactory>::HaltReason;
    type Spec = <BaseFactory as EvmFactory>::Spec;
    type BlockEnv = <BaseFactory as EvmFactory>::BlockEnv;
    type Precompiles = ArcologyPrecompiles;
    type Inspector = I;

    fn block(&self) -> &Self::BlockEnv {
        self.base_evm.block()
    }

    fn cfg_env(&self) -> &CfgEnv<Self::Spec> {
        self.base_evm.cfg_env()
    }

    fn chain_id(&self) -> u64 {
        self.base_evm.chain_id()
    }

    /// Runs `tx` with fresh hook reads and unique IDs seeded with its hash, then re-enables join
    /// phases for the next transaction.
    fn transact_raw(
        &mut self,
        tx: Self::Tx,
    ) -> Result<ResultAndState<Self::HaltReason>, Self::Error> {
        let precompiles = self.base_evm.precompiles_mut();
        precompiles.api_reads.clear();
        precompiles.uuids = Uuids::new(tx.encoded_bytes().map(keccak256).unwrap_or_default());
        let result = self.base_evm.transact_raw(tx);
        self.base_evm.precompiles_mut().in_join_phase = true;
        result
    }

    fn transact_system_call(
        &mut self,
        caller: Address,
        contract: Address,
        data: Bytes,
    ) -> Result<ResultAndState<Self::HaltReason>, Self::Error> {
        let precompiles = self.base_evm.precompiles_mut();
        precompiles.api_reads.clear();
        precompiles.in_join_phase = true;
        self.base_evm.transact_system_call(caller, contract, data)
    }

    fn finish(self) -> (Self::DB, EvmEnv<Self::Spec, Self::BlockEnv>) {
        self.base_evm.finish()
    }

    fn set_inspector_enabled(&mut self, enabled: bool) {
        self.base_evm.set_inspector_enabled(enabled);
    }

    fn components(&self) -> (&Self::DB, &Self::Inspector, &Self::Precompiles) {
        self.base_evm.components()
    }

    fn components_mut(&mut self) -> (&mut Self::DB, &mut Self::Inspector, &mut Self::Precompiles) {
        self.base_evm.components_mut()
    }
}

/// Preserves OP's block-scoped post-execution accounting through the wrapper.
impl<DB, I> PostExecEvm for ArcologyEvm<DB, I>
where
    DB: Database,
    I: Inspector<<BaseFactory as EvmFactory>::Context<DB>>,
{
    type Snapshot = <BaseEvm<DB, I> as PostExecEvm>::Snapshot;

    fn begin_post_exec_tx(&mut self, ctx: PostExecTxContext) {
        self.base_evm.begin_post_exec_tx(ctx);
    }

    fn take_last_post_exec_tx_result(&mut self) -> PostExecExecutedTx {
        self.base_evm.take_last_post_exec_tx_result()
    }

    fn refund_snapshot(&self) -> Self::Snapshot {
        self.base_evm.refund_snapshot()
    }

    fn seed_refund_snapshot(&mut self, state: Self::Snapshot) {
        self.base_evm.seed_refund_snapshot(state);
    }
}

/// Reth/Alloy factory that creates a complete OP EVM first and then installs
/// the registered Arcology call hooks into its precompile provider.
#[derive(Clone, Debug, Default)]
pub struct ArcologyEvmFactory {
    base_evm_factory: BaseFactory,
    router: CallRouter,
}

impl ArcologyEvmFactory {
    /// Creates a factory after checking every registered Arcology address
    /// against the complete OP precompile set.
    pub fn try_new(router: CallRouter) -> Result<Self, PrecompileCollisionError> {
        let op_precompiles = PrecompilesMap::from_static(Precompiles::latest());
        Self::ensure_no_collisions(&router, &op_precompiles)?;
        Ok(Self {
            base_evm_factory: BaseFactory::default(),
            router,
        })
    }

    pub fn router(&self) -> &CallRouter {
        &self.router
    }

    fn ensure_no_collisions(
        router: &CallRouter,
        precompiles: &PrecompilesMap,
    ) -> Result<(), PrecompileCollisionError> {
        // Never let Arcology replace an already registered OP/Ethereum precompile.
        for &address in router.handlers.keys() {
            if let Some(existing) = precompiles.get(&address) {
                return Err(PrecompileCollisionError {
                    address,
                    existing: existing.precompile_id().clone(),
                });
            }
        }
        Ok(())
    }

    /// Installs the router into the provider and warms the Arcology addresses beside OP's.
    fn try_inject_precompiles(
        &self,
        precompiles: &mut ArcologyPrecompiles,
    ) -> Result<(), PrecompileCollisionError> {
        // This receives the provider after the backend factory has populated OP's map.
        Self::ensure_no_collisions(&self.router, &precompiles.op)?;

        // Installing is safe because every target address was checked immediately above.
        precompiles
            .warm
            .extend(self.router.handlers.keys().copied());
        precompiles
            .warm
            .insert(ApiAddress::Multiprocessor.address());
        precompiles.router = self.router.clone();
        Ok(())
    }

    fn inject_into<DB, I>(&self, evm: &mut ArcologyEvm<DB, I>)
    where
        DB: Database,
        I: Inspector<<BaseFactory as EvmFactory>::Context<DB>>,
    {
        // try_new establishes this invariant; checking again protects the actual per-EVM map.
        self.try_inject_precompiles(evm.base_evm.precompiles_mut())
            .expect("Arcology precompile address collides with an OP precompile");
    }
}

impl EvmFactory for ArcologyEvmFactory {
    type Evm<DB: Database, I: Inspector<Self::Context<DB>>> = ArcologyEvm<DB, I>;
    type Context<DB: Database> = <BaseFactory as EvmFactory>::Context<DB>;
    type Tx = ArcologyTx;
    type Error<DBError: DBErrorMarker> = <BaseFactory as EvmFactory>::Error<DBError>;
    type HaltReason = <BaseFactory as EvmFactory>::HaltReason;
    type Spec = <BaseFactory as EvmFactory>::Spec;
    type BlockEnv = <BaseFactory as EvmFactory>::BlockEnv;
    type Precompiles = ArcologyPrecompiles;

    fn create_evm<DB: Database>(
        &self,
        db: DB,
        input: EvmEnv<Self::Spec, Self::BlockEnv>,
    ) -> Self::Evm<DB, NoOpInspector> {
        let mut evm = ArcologyEvm {
            base_evm: self.base_evm_factory.create_evm(db, input),
        };
        self.inject_into(&mut evm);
        evm
    }

    fn create_evm_with_inspector<DB: Database, I: Inspector<Self::Context<DB>>>(
        &self,
        db: DB,
        input: EvmEnv<Self::Spec, Self::BlockEnv>,
        inspector: I,
    ) -> Self::Evm<DB, I> {
        let mut evm = ArcologyEvm {
            base_evm: self
                .base_evm_factory
                .create_evm_with_inspector(db, input, inspector),
        };
        self.inject_into(&mut evm);
        evm
    }
}

/// Exposes the wrapped OP post-execution hooks to OP's block-executor adapter.
impl PostExecEvmFactoryHooks for ArcologyEvmFactory {
    type Snapshot = <BaseFactory as PostExecEvmFactoryHooks>::Snapshot;

    fn begin_post_exec_tx<DB, I>(evm: &mut Self::Evm<DB, I>, ctx: PostExecTxContext)
    where
        DB: Database,
        I: Inspector<Self::Context<DB>>,
    {
        evm.begin_post_exec_tx(ctx);
    }

    fn take_last_post_exec_tx_result<DB, I>(evm: &mut Self::Evm<DB, I>) -> PostExecExecutedTx
    where
        DB: Database,
        I: Inspector<Self::Context<DB>>,
    {
        evm.take_last_post_exec_tx_result()
    }

    fn refund_snapshot<DB, I>(evm: &Self::Evm<DB, I>) -> Self::Snapshot
    where
        DB: Database,
        I: Inspector<Self::Context<DB>>,
    {
        evm.refund_snapshot()
    }

    fn seed_refund_snapshot<DB, I>(evm: &mut Self::Evm<DB, I>, state: Self::Snapshot)
    where
        DB: Database,
        I: Inspector<Self::Context<DB>>,
    {
        evm.seed_refund_snapshot(state);
    }
}
