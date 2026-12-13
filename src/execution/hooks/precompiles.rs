//! Precompile provider that gives Arcology call hooks the frame's full EVM context.

use super::super::Recorder;
use super::{ApiAddress, CallRouter, Uuids, dispatch_precompile, multiprocessor};
use alloy_evm::{
    Database,
    env::BlockEnvironment,
    precompiles::PrecompilesMap,
    revm::{
        Context, Journal,
        context::{Cfg, Transaction},
        handler::PrecompileProvider,
        interpreter::{CallInputs, InterpreterResult},
        primitives::AddressSet,
    },
};
use std::sync::Arc;

/// Routes the Multiprocessor address to the multiprocessor, registered Arcology addresses to the
/// hook router, and every other address to the backend's precompiles.
#[allow(missing_debug_implementations)]
pub struct ArcologyPrecompiles {
    /// Backend (OP/Ethereum) precompiles only.
    pub(in crate::execution) op: PrecompilesMap,
    pub(in crate::execution) router: CallRouter,
    /// Accesses made by the hooks and the multiprocessor's jobs during the current transaction.
    pub(in crate::execution) api_reads: Recorder,
    /// False only while a planned trigger runs its fork phase.
    pub(in crate::execution) in_join_phase: bool,
    /// The current transaction's unique IDs, seeded with its hash at transaction start.
    pub(in crate::execution) uuids: Uuids,
    /// Backend addresses plus the Arcology addresses; warmed at transaction start.
    pub(in crate::execution) warm: AddressSet,
    /// The state below this EVM's transaction, read by the multiprocessor's jobs; set by the
    /// sequence executor. Without it, `run` reverts.
    pub(in crate::execution) parent: Option<Arc<dyn multiprocessor::ParentDb>>,
    /// Runs the multiprocessor's jobs; set by the sequence executor. Without it, `run` reverts.
    pub(in crate::execution) runner: Option<multiprocessor::Runner>,
}

/// Construction before the Arcology hooks are installed.
impl ArcologyPrecompiles {
    /// Wraps the backend's precompile map with no Arcology hooks; `ArcologyEvmFactory` installs them.
    pub(in crate::execution) fn new(op: PrecompilesMap) -> Self {
        Self {
            warm: op.addresses().copied().collect(),
            op,
            router: CallRouter::default(),
            api_reads: Recorder::new(0),
            in_join_phase: true,
            uuids: Uuids::default(),
            parent: None,
            runner: None,
        }
    }
}

/// Lets revm run Arcology hooks with `&mut` access to the EVM context.
impl<BlockEnv, TxEnv, CfgEnv, DB, Chain>
    PrecompileProvider<Context<BlockEnv, TxEnv, CfgEnv, DB, Journal<DB>, Chain>>
    for ArcologyPrecompiles
where
    BlockEnv: BlockEnvironment,
    TxEnv: Transaction,
    CfgEnv: Cfg,
    DB: Database,
{
    type Output = InterpreterResult;

    /// Forwards the spec to the backend's precompiles, whose address set never changes with it.
    fn set_spec(&mut self, spec: CfgEnv::Spec) -> bool {
        <PrecompilesMap as PrecompileProvider<
            Context<BlockEnv, TxEnv, CfgEnv, DB, Journal<DB>, Chain>,
        >>::set_spec(&mut self.op, spec)
    }

    /// Runs the Multiprocessor address through the multiprocessor, registered Arcology addresses
    /// through the hook router, and the rest through the backend.
    fn run(
        &mut self,
        context: &mut Context<BlockEnv, TxEnv, CfgEnv, DB, Journal<DB>, Chain>,
        inputs: &CallInputs,
    ) -> Result<Option<InterpreterResult>, String> {
        if inputs.bytecode_address == ApiAddress::Multiprocessor.address() {
            return multiprocessor::run(self, context, inputs).map(Some);
        }
        if !self.router.handlers.contains_key(&inputs.bytecode_address) {
            return self.op.run(context, inputs);
        }
        dispatch_precompile(
            &self.router,
            context,
            inputs,
            &mut self.api_reads,
            self.in_join_phase,
            &self.uuids,
        )
        .map(Some)
    }

    /// Returns the backend and Arcology addresses.
    fn warm_addresses(&self) -> &AddressSet {
        &self.warm
    }
}
