use super::{CallHandler, I256Handler, II256, IRuntime, IU256, RuntimeHandler, U256Handler};
use crate::crdt::{
    self, Scalar,
    state::{DeltaOp, Status},
};
use crate::execution::{
    ApiAddress, ArcologyEvmFactory, ArcologyTx, CallInput, CallOutput, CallRouter, CallScheme,
    EvmStateCommitter, ExitStatus, JobResult, Recorder, StateDb, Uuids, key::Key, scalar,
};
use crate::namespace::Namespace;
use crate::namespace::codec::VERSION;
use crate::orchestrator::{
    meta::MetaFieldId as Property,
    planner::{self, Plan},
    scheduler::{ID, Job},
};
use crate::store::SlotStore;
use alloy_evm::{
    Evm, EvmEnv, EvmFactory, EvmInternals,
    revm::{
        Journal,
        context::{BlockEnv, CfgEnv, JournalTr, TxEnv},
        context_interface::cfg::GasParams,
        database::{EmptyDB, InMemoryDB},
        primitives::hardfork::SpecId,
        state::{Account, AccountInfo, Bytecode},
    },
};
use alloy_primitives::{Address, B256, Bytes, I256, KECCAK256_EMPTY, TxKind, U256, keccak256};
use alloy_sol_types::{SolCall, SolValue};

fn invoke(
    journal: &mut Journal<EmptyDB>,
    owner: Address,
    call: &impl SolCall,
    scheme: CallScheme,
    value: U256,
) -> CallOutput {
    let block = BlockEnv::default();
    let cfg: CfgEnv = CfgEnv::default();
    let tx = TxEnv::default();
    let data = call.abi_encode();
    let input = CallInput {
        gas_params: &GasParams::default(),
        spec: SpecId::default(),
        in_join_phase: false,
        uuids: &Uuids::default(),
        caller: owner,
        target: ApiAddress::U256.address(),
        code_address: ApiAddress::U256.address(),
        value,
        input: &data,
        gas_limit: 500_000,
        scheme,
    };
    let mut internals = EvmInternals::new(journal, &block, &cfg, &tx);
    let mut router = CallRouter::new();
    router
        .register(ApiAddress::U256.address(), U256Handler)
        .unwrap();
    router
        .dispatch(&input, &mut internals, &mut Recorder::new(0))
        .unwrap()
        .unwrap()
}

fn scalar_key(handle: Address) -> B256 {
    scalar::KeyCodec::encode(Namespace::U256, scalar::Flag::User, 2, handle).into()
}

fn slots(handle: Address) -> scalar::Scalar {
    scalar::Scalar::new(scalar::KeyCodec::derive_key(
        Namespace::U256,
        scalar_key(handle).into(),
    ))
}

/// The slots the U256 handler derives for the caller's `key`.
fn key_slots(key: B256) -> scalar::Scalar {
    scalar::Scalar::new(scalar::KeyCodec::derive_key(Namespace::U256, key.into()))
}

fn invoke_delta(
    journal: &mut Journal<EmptyDB>,
    owner: Address,
    handle: Address,
    delta: DeltaOp<U256>,
    scheme: CallScheme,
    value: U256,
) -> CallOutput {
    match delta {
        DeltaOp::Add(delta) => invoke(
            journal,
            owner,
            &IU256::addCall {
                key: scalar_key(handle),
                delta,
            },
            scheme,
            value,
        ),
        DeltaOp::Sub(delta) => invoke(
            journal,
            owner,
            &IU256::subCall {
                key: scalar_key(handle),
                delta,
            },
            scheme,
            value,
        ),
    }
}

fn stored_values(
    journal: &mut Journal<EmptyDB>,
    owner: Address,
    keys: scalar::Scalar,
) -> [U256; 5] {
    [
        keys.min,
        keys.max,
        keys.value,
        keys.pos_delta,
        keys.neg_delta,
    ]
    .map(|key| journal.sload(owner, key).unwrap().data)
}

#[test]
fn scalar_handler_recognizes_slots_through_the_trait() {
    use strum::IntoEnumIterator;

    let handler: &dyn CallHandler = &U256Handler;
    for handle in [Address::ZERO, Address::repeat_byte(0xff)] {
        let keys = slots(handle);
        for slot in [
            keys.min,
            keys.max,
            keys.value,
            keys.pos_delta,
            keys.neg_delta,
        ] {
            assert!(handler.is_valid_slot(slot));
        }
        for field in 5..=u8::MAX {
            assert!(!handler.is_valid_slot(scalar::KeyCodec::encode(
                Namespace::U256,
                scalar::Flag::User,
                field,
                handle
            )));
        }
        for api in ApiAddress::iter().filter(|api| *api != ApiAddress::U256) {
            let mut bytes =
                scalar::KeyCodec::encode(Namespace::U256, scalar::Flag::User, 0, handle)
                    .to_be_bytes::<32>();
            bytes[5] = api as u8;
            assert!(!handler.is_valid_slot(U256::from_be_bytes(bytes)));
        }

        // Reject malformed namespace, version, and reserved bytes.
        for index in [0, 4, 6] {
            let mut bytes = keys.value.to_be_bytes::<32>();
            bytes[index] ^= 0xff;
            assert!(!handler.is_valid_slot(U256::from_be_bytes(bytes)));
        }
    }
    assert!(!handler.is_valid_slot(U256::ZERO));
    assert!(!handler.is_valid_slot(U256::MAX));
}

#[test]
fn any_user_key_maps_to_private_slots_per_namespace() {
    let owner = Address::repeat_byte(0x11);
    let mut journal: Journal<EmptyDB> = Journal::new(EmptyDB::default());
    for key in [
        B256::ZERO,
        B256::from(U256::from(5)),
        B256::repeat_byte(0xff),
    ] {
        let init = IU256::initCall {
            key,
            min: U256::ZERO,
            max: U256::from(100),
        };
        let output = invoke(&mut journal, owner, &init, CallScheme::Call, U256::ZERO);
        assert_eq!(output.status, ExitStatus::Return);
        assert_eq!(B256::abi_decode_validate(&output.output).unwrap(), key);

        // The same user key maps to different slots in the U256 and I256 namespaces.
        let unsigned = scalar::KeyCodec::derive_key(Namespace::U256, key.into());
        let signed = scalar::KeyCodec::derive_key(Namespace::I256, key.into());
        assert_ne!(unsigned, signed);
        assert!(U256Handler.is_valid_slot(unsigned));
        assert!(I256Handler.is_valid_slot(signed));
        assert_eq!(
            stored_values(&mut journal, owner, scalar::Scalar::new(unsigned)),
            [
                U256::ZERO,
                U256::from(100),
                U256::ZERO,
                U256::ZERO,
                U256::ZERO
            ]
        );
    }
}

#[test]
fn scalar_calls_preserve_all_24_instance_key_bytes() {
    let owner = Address::repeat_byte(0x11);
    let first = scalar_key(Address::with_last_byte(1));
    let mut second = first;
    second[8] = 1;
    let mut journal: Journal<EmptyDB> = Journal::new(EmptyDB::default());
    for (key, delta) in [(first, U256::from(11)), (second, U256::from(22))] {
        let init = IU256::initCall {
            key,
            min: U256::ZERO,
            max: U256::from(100),
        };
        assert_eq!(
            invoke(&mut journal, owner, &init, CallScheme::Call, U256::ZERO).status,
            ExitStatus::Return
        );
        let add = IU256::addCall { key, delta };
        assert_eq!(
            invoke(&mut journal, owner, &add, CallScheme::Call, U256::ZERO).status,
            ExitStatus::Return
        );
    }
    for (key, expected) in [(first, U256::from(11)), (second, U256::from(22))] {
        let output = invoke(
            &mut journal,
            owner,
            &IU256::getCall { key },
            CallScheme::StaticCall,
            U256::ZERO,
        );
        assert_eq!(output.status, ExitStatus::Return);
        assert_eq!(U256::abi_decode_validate(&output.output).unwrap(), expected);
    }
    assert_eq!(journal.evm_state()[&owner].storage.len(), 10);
}

#[test]
fn native_scalar_calls_record_each_field_access() {
    let mut journal: Journal<EmptyDB> = Journal::new(EmptyDB::default());
    let owner = Address::repeat_byte(0x11);
    let handle = Address::with_last_byte(1);
    let block = BlockEnv::default();
    let cfg: CfgEnv = CfgEnv::default();
    let tx = TxEnv::default();
    let mut internals = EvmInternals::new(&mut journal, &block, &cfg, &tx);
    let mut router = CallRouter::new();
    router
        .register(ApiAddress::U256.address(), U256Handler)
        .unwrap();
    let mut recorder = Recorder::new(55);
    let get = IU256::getCall {
        key: scalar_key(handle),
    }
    .abi_encode();
    for (index, (data, scheme)) in [
        (
            IU256::initCall {
                key: scalar_key(handle),
                min: U256::ZERO,
                max: U256::from(100),
            }
            .abi_encode(),
            CallScheme::Call,
        ),
        (
            IU256::addCall {
                key: scalar_key(handle),
                delta: U256::from(12),
            }
            .abi_encode(),
            CallScheme::Call,
        ),
        (
            IU256::subCall {
                key: scalar_key(handle),
                delta: U256::from(5),
            }
            .abi_encode(),
            CallScheme::Call,
        ),
        (get.clone(), CallScheme::Call),
        (get, CallScheme::StaticCall),
    ]
    .into_iter()
    .enumerate()
    {
        let input = CallInput {
            gas_params: &GasParams::default(),
            spec: SpecId::default(),
            in_join_phase: false,
            uuids: &Uuids::default(),
            caller: owner,
            target: ApiAddress::U256.address(),
            code_address: ApiAddress::U256.address(),
            value: U256::ZERO,
            input: &data,
            gas_limit: 500_000,
            scheme,
        };
        let output = router
            .dispatch(&input, &mut internals, &mut recorder)
            .unwrap()
            .unwrap();
        assert_eq!(output.status, ExitStatus::Return);
        if index >= 3 {
            assert_eq!(
                U256::abi_decode_validate(&output.output).unwrap(),
                U256::from(7)
            );
        }
        let records = recorder.drain();
        assert_eq!(records.len(), if index < 3 { 5 } else { 1 });
        let slots = slots(handle);
        for slot in [
            slots.min,
            slots.max,
            slots.value,
            slots.pos_delta,
            slots.neg_delta,
        ]
        .into_iter()
        .filter(|slot| index < 3 || *slot == slots.value)
        {
            let record = records
                .iter()
                .find(|record| record.key == Key::Storage(owner, slot))
                .unwrap();
            assert_eq!(record.id.global, 55);
            let operations = record.data.operations;
            assert_eq!(operations.reads.count(), 0);
            assert_eq!(operations.writes.count(), 1);
            assert_eq!(
                operations.deltas.count(),
                u32::from((index == 1 || index == 2) && slot == slots.value)
            );
            assert_eq!(operations.removes.count(), 0);
        }
    }
}

#[test]
fn signed_scalar_calls_record_writes_and_deltas() {
    let owner = Address::repeat_byte(0x11);
    let key = scalar::KeyCodec::encode(Namespace::I256, scalar::Flag::User, 2, Address::ZERO);
    let slots = scalar::Scalar::new(scalar::KeyCodec::derive_key(Namespace::I256, key));
    let mut journal: Journal<EmptyDB> = Journal::new(EmptyDB::default());
    let block = BlockEnv::default();
    let cfg: CfgEnv = CfgEnv::default();
    let tx = TxEnv::default();
    let mut internals = EvmInternals::new(&mut journal, &block, &cfg, &tx);
    let mut recorder = Recorder::new(9);
    for (index, data) in [
        II256::initCall {
            key: key.into(),
            min: I256::unchecked_from(-100),
            max: I256::unchecked_from(100),
        }
        .abi_encode(),
        II256::addCall {
            key: key.into(),
            delta: U256::from(7),
        }
        .abi_encode(),
        II256::subCall {
            key: key.into(),
            delta: U256::from(12),
        }
        .abi_encode(),
        II256::getCall { key: key.into() }.abi_encode(),
    ]
    .into_iter()
    .enumerate()
    {
        let input = CallInput {
            gas_params: &GasParams::default(),
            spec: SpecId::default(),
            in_join_phase: false,
            uuids: &Uuids::default(),
            caller: owner,
            target: ApiAddress::I256.address(),
            code_address: ApiAddress::I256.address(),
            value: U256::ZERO,
            input: &data,
            gas_limit: 500_000,
            scheme: CallScheme::Call,
        };
        let output = I256Handler
            .call(key, &input, &mut internals, &mut recorder)
            .unwrap();
        assert_eq!(output.status, ExitStatus::Return);
        if index == 3 {
            assert_eq!(
                I256::abi_decode_validate(&output.output).unwrap(),
                I256::unchecked_from(-5)
            );
        }
    }
    let records = recorder.drain();
    assert_eq!(records.len(), 5);
    for slot in [
        slots.min,
        slots.max,
        slots.value,
        slots.pos_delta,
        slots.neg_delta,
    ] {
        let record = records
            .iter()
            .find(|record| record.key == Key::Storage(owner, slot))
            .unwrap();
        assert_eq!(record.data.operations.reads.count(), 0);
        assert_eq!(
            record.data.operations.writes.count(),
            3 + u32::from(slot == slots.value)
        );
        assert_eq!(
            record.data.operations.deltas.count(),
            2 * u32::from(slot == slots.value)
        );
        assert_eq!(record.data.operations.removes.count(), 0);
    }
}

#[test]
fn native_records_are_isolated_between_evms_and_transactions() {
    let owner = Address::repeat_byte(0x11);
    let first = Address::with_last_byte(1);
    let second = Address::with_last_byte(2);
    let mut router = CallRouter::new();
    router
        .register(ApiAddress::U256.address(), U256Handler)
        .unwrap();
    let factory = ArcologyEvmFactory::try_new(router).unwrap();
    let mut left =
        factory.create_evm_with_inspector(EmptyDB::default(), EvmEnv::default(), Recorder::new(7));
    let mut right =
        factory.create_evm_with_inspector(EmptyDB::default(), EvmEnv::default(), Recorder::new(8));
    for (evm, handles) in [
        (&mut left, &[first][..]),
        (&mut right, &[first, second][..]),
    ] {
        for &handle in handles {
            assert!(
                evm.transact(ArcologyTx::from(TxEnv {
                    caller: owner,
                    kind: TxKind::Call(ApiAddress::U256.address()),
                    data: IU256::getCall {
                        key: scalar_key(handle)
                    }
                    .abi_encode()
                    .into(),
                    gas_limit: 500_000,
                    gas_price: 0,
                    ..Default::default()
                }))
                .unwrap()
                .result
                .is_success()
            );
        }
    }
    for (evm, handle, id) in [(&mut left, first, 7), (&mut right, second, 8)] {
        let reads = evm.drain_recorder();
        assert_eq!(reads.len(), 1);
        for slot in &[slots(handle).value] {
            let read = reads
                .iter()
                .find(|read| read.key == Key::Storage(owner, *slot))
                .unwrap();
            assert_eq!(read.id.global, id);
            assert_eq!(read.data.operations.reads.count(), 0);
            assert_eq!(read.data.operations.writes.count(), 1);
            assert_eq!(read.data.operations.deltas.count(), 0);
        }
        assert!(evm.drain_recorder().is_empty());
    }
    left.reset_reads(99);
    left.transact(ArcologyTx::from(TxEnv {
        caller: owner,
        kind: TxKind::Call(ApiAddress::U256.address()),
        data: IU256::getCall {
            key: scalar_key(second),
        }
        .abi_encode()
        .into(),
        gas_limit: 500_000,
        gas_price: 0,
        ..Default::default()
    }))
    .unwrap();
    let reads = left.drain_recorder();
    assert_eq!(reads.len(), 1);
    assert!(reads.iter().all(|read| read.id.global == 99));
    for slot in &[slots(second).value] {
        assert!(
            reads
                .iter()
                .any(|read| read.key == Key::Storage(owner, *slot))
        );
    }
    assert!(right.drain_recorder().is_empty());
}

#[test]
fn native_writes_and_opcode_reads_merge_even_when_the_contract_reverts() {
    let owner = Address::repeat_byte(0x22);
    let handle = Address::with_last_byte(1);
    let slot = slots(handle).value;
    let mut router = CallRouter::new();
    router
        .register(ApiAddress::U256.address(), U256Handler)
        .unwrap();
    let factory = ArcologyEvmFactory::try_new(router).unwrap();
    for exit in [0xf3, 0xfd] {
        // Read the value with SLOAD, then forward calldata to SCALAR.get using STATICCALL.
        let mut code = vec![0x7f];
        code.extend_from_slice(&slot.to_be_bytes::<32>());
        code.extend_from_slice(&[
            0x54, 0x50, 0x36, 0x60, 0, 0x60, 0, 0x37, 0x60, 0x20, 0x60, 0, 0x36, 0x60, 0, 0x60,
            0x85, 0x61, 0xff, 0xff, 0xfa, 0x50, 0x60, 0x20, 0x60, 0, exit,
        ]);
        let code = Bytecode::new_raw(code.into());
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            owner,
            AccountInfo {
                code_hash: code.hash_slow(),
                code: Some(code),
                ..Default::default()
            },
        );
        db.insert_account_storage(owner, slots(handle).max, U256::from(100))
            .unwrap();
        db.insert_account_storage(owner, slot, U256::from(42))
            .unwrap();
        db.insert_account_storage(owner, slots(handle).pos_delta, U256::from(5))
            .unwrap();
        let mut evm = factory.create_evm_with_inspector(db, EvmEnv::default(), Recorder::new(33));
        let result = evm
            .transact(ArcologyTx::from(TxEnv {
                caller: Address::repeat_byte(0x11),
                kind: TxKind::Call(owner),
                data: IU256::getCall {
                    key: scalar_key(handle),
                }
                .abi_encode()
                .into(),
                gas_limit: 500_000,
                gas_price: 0,
                ..Default::default()
            }))
            .unwrap();
        assert_eq!(result.result.is_success(), exit == 0xf3);
        assert_eq!(
            U256::abi_decode_validate(result.result.output().unwrap()).unwrap(),
            U256::from(47)
        );
        let account = &result.state[&owner];
        assert_eq!(account.storage[&slot].present_value(), U256::from(42));
        assert_eq!(
            account.storage[&slots(handle).pos_delta].present_value(),
            U256::from(5)
        );
        let reads = evm.drain_recorder();
        assert!(reads.iter().all(|read| read.id.global == 33));
        let storage: Vec<_> = reads
            .iter()
            .filter(|read| matches!(read.key, Key::Storage(..)))
            .collect();
        assert_eq!(storage.len(), 1);
        let value_read = storage
            .iter()
            .find(|read| read.key == Key::Storage(owner, slot))
            .unwrap();
        assert_eq!(value_read.data.operations.reads.count(), 1);
        assert_eq!(value_read.data.operations.writes.count(), 1);
        assert_eq!(value_read.data.operations.deltas.count(), 0);

        let outcome = JobResult::<(), _>::new(ID::new(0, 33), Ok(result), None, reads);
        let records = outcome.to_records(outcome.id);
        let value = records
            .iter()
            .find(|record| record.key == Key::Storage(owner, slot))
            .unwrap();
        assert_eq!(value.data.operations.reads.count(), 1);
        assert_eq!(value.data.operations.writes.count(), 1);
        assert_eq!(value.data.operations.deltas.count(), 0);
    }
}

#[test]
fn scalar_store_and_load_round_trip() {
    let mut journal: Journal<EmptyDB> = Journal::new(EmptyDB::default());
    let owner = Address::repeat_byte(0x11);
    let block = BlockEnv::default();
    let cfg: CfgEnv = CfgEnv::default();
    let tx = TxEnv::default();
    let mut internals = EvmInternals::new(&mut journal, &block, &cfg, &tx);
    for (index, (min, max, value)) in [
        (U256::ZERO, U256::ZERO, U256::ZERO),
        (U256::from(10), U256::from(100), U256::from(50)),
        (U256::ZERO, U256::MAX, U256::MAX),
    ]
    .into_iter()
    .enumerate()
    {
        let handle = Address::with_last_byte(index as u8);
        let state = crdt::Scalar::<U256> {
            min,
            max,
            value,
            delta: None,
        };
        let keys = scalar::Scalar::new(scalar::KeyCodec::derive_key(
            Namespace::U256,
            scalar_key(handle).into(),
        ));
        assert_eq!(keys, slots(handle));
        keys.store(&mut internals, owner, &state, &mut Recorder::new(0))
            .unwrap();
        assert_eq!(
            keys.load::<U256, _>(&mut internals, owner).unwrap(),
            (state, keys)
        );
    }
}

#[test]
fn scalar_load_sees_journal_changes_and_checkpoint_reverts() {
    let mut journal = Journal::new(EmptyDB::default());
    let owner = Address::repeat_byte(0x11);
    let call = IU256::initCall {
        key: scalar_key(Address::with_last_byte(1)),
        min: U256::ZERO,
        max: U256::from(100),
    };
    invoke(&mut journal, owner, &call, CallScheme::Call, U256::ZERO);
    let checkpoint = journal.checkpoint();
    let block = BlockEnv::default();
    let cfg: CfgEnv = CfgEnv::default();
    let tx = TxEnv::default();
    {
        let mut internals = EvmInternals::new(&mut journal, &block, &cfg, &tx);
        internals
            .sstore(owner, key_slots(call.key).value, U256::from(50))
            .unwrap();
        let (state, loaded_slots) = key_slots(call.key)
            .load::<U256, _>(&mut internals, owner)
            .unwrap();
        assert_eq!(loaded_slots, key_slots(call.key));
        assert_eq!(state.value, U256::from(50));
        assert_eq!((state.min, state.max), (call.min, call.max));
        assert_eq!(state.delta, None);
    }
    journal.checkpoint_revert(checkpoint);
    let mut internals = EvmInternals::new(&mut journal, &block, &cfg, &tx);
    let (state, _) = key_slots(call.key)
        .load::<U256, _>(&mut internals, owner)
        .unwrap();
    assert_eq!(state.value, U256::ZERO);
    assert_eq!((state.min, state.max), (call.min, call.max));
}

#[test]
fn scalar_store_and_load_preserve_full_width_pending_deltas() {
    let mut journal: Journal<EmptyDB> = Journal::new(EmptyDB::default());
    let owner = Address::repeat_byte(0x11);
    let block = BlockEnv::default();
    let cfg: CfgEnv = CfgEnv::default();
    let tx = TxEnv::default();
    let mut internals = EvmInternals::new(&mut journal, &block, &cfg, &tx);
    for (index, (value, delta)) in [
        (U256::ZERO, DeltaOp::Add(U256::MAX)),
        (U256::MAX, DeltaOp::Sub(U256::MAX)),
        (U256::from(1) << 255, DeltaOp::Sub(U256::from(1) << 255)),
        (U256::from(50), DeltaOp::Sub(U256::from(7))),
    ]
    .into_iter()
    .enumerate()
    {
        let handle = Address::with_last_byte(index as u8);
        let state = crdt::Scalar::<U256> {
            min: U256::ZERO,
            max: U256::MAX,
            value,
            delta: Some(delta),
        };
        let keys = slots(handle);
        keys.store(&mut internals, owner, &state, &mut Recorder::new(0))
            .unwrap();
        assert_eq!(
            keys.load::<U256, _>(&mut internals, owner).unwrap(),
            (state, keys)
        );
        let expected = match delta {
            DeltaOp::Add(magnitude) => (magnitude, U256::ZERO),
            DeltaOp::Sub(magnitude) => (U256::ZERO, magnitude),
        };
        assert_eq!(
            (
                internals.read(owner, keys.pos_delta).unwrap(),
                internals.read(owner, keys.neg_delta).unwrap(),
            ),
            expected
        );
    }
}

#[test]
fn scalar_store_rejects_invalid_pending_arithmetic_before_writing() {
    for (value, delta) in [
        (U256::MAX, DeltaOp::Add(U256::from(1))),
        (U256::ZERO, DeltaOp::Sub(U256::from(1))),
    ] {
        let mut journal: Journal<EmptyDB> = Journal::new(EmptyDB::default());
        let block = BlockEnv::default();
        let cfg: CfgEnv = CfgEnv::default();
        let tx = TxEnv::default();
        let state = crdt::Scalar::<U256> {
            value,
            delta: Some(delta),
            ..Default::default()
        };
        {
            let mut internals = EvmInternals::new(&mut journal, &block, &cfg, &tx);
            assert!(
                slots(Address::ZERO)
                    .store(&mut internals, Address::ZERO, &state, &mut Recorder::new(0))
                    .is_err()
            );
        }
        assert!(journal.evm_state().is_empty());
    }
}

#[test]
fn initializes_five_fields_and_returns_the_supplied_key() {
    let mut journal = Journal::new(EmptyDB::default());
    let owner = Address::repeat_byte(0x11);
    let call = IU256::initCall {
        key: scalar_key(Address::repeat_byte(0x33)),
        min: U256::from(10),
        max: U256::from(100),
    };
    let output = invoke(&mut journal, owner, &call, CallScheme::Call, U256::ZERO);
    assert_eq!(output.status, ExitStatus::Return);
    assert_eq!(B256::abi_decode_validate(&output.output).unwrap(), call.key);
    assert!(journal.evm_state()[&owner].is_touched());
    assert_eq!(journal.evm_state()[&owner].storage.len(), 5);
    assert_eq!(
        stored_values(&mut journal, owner, slots(Address::repeat_byte(0x33))),
        [call.min, call.max, U256::ZERO, U256::ZERO, U256::ZERO]
    );
    let keys = slots(Address::repeat_byte(0x33));
    for (field, slot) in [
        keys.min,
        keys.max,
        keys.value,
        keys.pos_delta,
        keys.neg_delta,
    ]
    .into_iter()
    .enumerate()
    {
        let bytes = slot.to_be_bytes::<32>();
        assert_eq!(&bytes[..6], &[b'A', b'R', b'C', b'O', VERSION, 0x85]);
        assert_eq!(bytes[6], 0);
        assert_eq!(&bytes[7..27], &keccak256(call.key)[..20]);
        assert_eq!(bytes[27], field as u8);
    }
}

#[test]
fn caller_and_handle_namespaces_are_independent() {
    let mut journal = Journal::new(EmptyDB::default());
    let alice = Address::repeat_byte(0x11);
    let bob = Address::repeat_byte(0x22);
    let first = Address::with_last_byte(1);
    let second = Address::with_last_byte(2);
    for (owner, handle, min) in [(alice, first, 10), (alice, second, 20), (bob, first, 30)] {
        let call = IU256::initCall {
            key: scalar_key(handle),
            min: U256::from(min),
            max: U256::from(100),
        };
        assert_eq!(
            invoke(&mut journal, owner, &call, CallScheme::Call, U256::ZERO).status,
            ExitStatus::Return
        );
    }
    for (owner, handle, expected) in [(alice, first, 10), (alice, second, 20), (bob, first, 30)] {
        assert_eq!(
            journal.sload(owner, slots(handle).min).unwrap().data,
            U256::from(expected)
        );
    }
}

#[test]
fn invalid_initialization_leaves_the_journal_unchanged() {
    let mut journal = Journal::new(EmptyDB::default());
    let owner = Address::repeat_byte(0x11);
    for (min, max) in [(20, 10), (1, 0)] {
        let call = IU256::initCall {
            key: scalar_key(Address::with_last_byte(1)),
            min: U256::from(min),
            max: U256::from(max),
        };
        assert_eq!(
            invoke(&mut journal, owner, &call, CallScheme::Call, U256::ZERO).status,
            ExitStatus::Revert
        );
    }
    let call = IU256::initCall {
        key: scalar_key(Address::with_last_byte(1)),
        min: U256::ZERO,
        max: U256::from(100),
    };
    for (scheme, value) in [
        (CallScheme::StaticCall, U256::ZERO),
        (CallScheme::CallCodeOrDelegateCall, U256::ZERO),
        (CallScheme::Call, U256::from(1)),
    ] {
        assert_eq!(
            invoke(&mut journal, owner, &call, scheme, value).status,
            ExitStatus::Revert
        );
    }
    assert!(journal.evm_state().is_empty());
}

#[test]
fn initialization_reverts_with_the_journal_checkpoint() {
    let mut journal: Journal<EmptyDB> = Journal::new(EmptyDB::default());
    let owner = Address::repeat_byte(0x11);
    let call = IU256::initCall {
        key: scalar_key(Address::with_last_byte(1)),
        min: U256::from(10),
        max: U256::from(100),
    };
    let checkpoint = journal.checkpoint();
    invoke(&mut journal, owner, &call, CallScheme::Call, U256::ZERO);
    journal.checkpoint_revert(checkpoint);
    assert_eq!(
        stored_values(&mut journal, owner, key_slots(call.key)),
        [U256::ZERO; 5]
    );
}

#[test]
fn add_and_sub_keep_deltas_pending_across_get_calls() {
    let mut journal = Journal::new(EmptyDB::default());
    let owner = Address::repeat_byte(0x11);
    let handle = Address::with_last_byte(1);
    let init = IU256::initCall {
        key: scalar_key(handle),
        min: U256::from(10),
        max: U256::from(100),
    };
    invoke(&mut journal, owner, &init, CallScheme::Call, U256::ZERO);
    for (delta, expected) in [
        (DeltaOp::Add(U256::from(50)), 50),
        (DeltaOp::Sub(U256::from(20)), 30),
        (DeltaOp::Add(U256::from(70)), 100),
        (DeltaOp::Sub(U256::from(90)), 10),
        (DeltaOp::Add(U256::ZERO), 10),
        (DeltaOp::Sub(U256::ZERO), 10),
    ] {
        let output = invoke_delta(
            &mut journal,
            owner,
            handle,
            delta,
            CallScheme::Call,
            U256::ZERO,
        );
        assert_eq!(output.status, ExitStatus::Return);
        assert!(bool::abi_decode_validate(&output.output).unwrap());
        let value = U256::from(expected);
        let output = invoke(
            &mut journal,
            owner,
            &IU256::getCall {
                key: scalar_key(handle),
            },
            CallScheme::StaticCall,
            U256::ZERO,
        );
        assert_eq!(U256::abi_decode_validate(&output.output).unwrap(), value);
        assert_eq!(
            stored_values(&mut journal, owner, slots(handle)),
            [init.min, init.max, U256::ZERO, value, U256::ZERO]
        );
    }
}

#[test]
fn get_preserves_pending_deltas_for_later_updates() {
    let mut journal = Journal::new(EmptyDB::default());
    let owner = Address::repeat_byte(0x11);
    let handle = Address::with_last_byte(1);
    invoke(
        &mut journal,
        owner,
        &IU256::initCall {
            key: scalar_key(handle),
            min: U256::ZERO,
            max: U256::from(100),
        },
        CallScheme::Call,
        U256::ZERO,
    );
    for (delta, expected) in [
        (DeltaOp::Add(U256::from(20)), 20),
        (DeltaOp::Add(U256::from(30)), 50),
        (DeltaOp::Sub(U256::from(5)), 45),
    ] {
        let output = invoke_delta(
            &mut journal,
            owner,
            handle,
            delta,
            CallScheme::Call,
            U256::ZERO,
        );
        assert_eq!(output.status, ExitStatus::Return);
        assert_eq!(
            journal.sload(owner, slots(handle).value).unwrap().data,
            U256::ZERO
        );
        assert_eq!(
            journal.sload(owner, slots(handle).pos_delta).unwrap().data,
            U256::from(expected)
        );
    }
    // Bounds are checked against value plus all pending updates, without materializing.
    let output = invoke(
        &mut journal,
        owner,
        &IU256::addCall {
            key: scalar_key(handle),
            delta: U256::from(60),
        },
        CallScheme::Call,
        U256::ZERO,
    );
    assert_eq!(output.status, ExitStatus::Revert);
    assert_eq!(
        journal.sload(owner, slots(handle).pos_delta).unwrap().data,
        U256::from(45)
    );
    let output = invoke(
        &mut journal,
        owner,
        &IU256::getCall {
            key: scalar_key(handle),
        },
        CallScheme::StaticCall,
        U256::ZERO,
    );
    assert_eq!(
        U256::abi_decode_validate(&output.output).unwrap(),
        U256::from(45)
    );
    assert_eq!(
        journal.sload(owner, slots(handle).value).unwrap().data,
        U256::ZERO
    );
    assert_eq!(
        journal.sload(owner, slots(handle).pos_delta).unwrap().data,
        U256::from(45)
    );
    invoke(
        &mut journal,
        owner,
        &IU256::subCall {
            key: scalar_key(handle),
            delta: U256::from(10),
        },
        CallScheme::Call,
        U256::ZERO,
    );
    assert_eq!(
        journal.sload(owner, slots(handle).value).unwrap().data,
        U256::ZERO
    );
    assert_eq!(
        journal.sload(owner, slots(handle).neg_delta).unwrap().data,
        U256::ZERO
    );
    let output = invoke(
        &mut journal,
        owner,
        &IU256::getCall {
            key: scalar_key(handle),
        },
        CallScheme::StaticCall,
        U256::ZERO,
    );
    assert_eq!(
        U256::abi_decode_validate(&output.output).unwrap(),
        U256::from(35)
    );
    assert_eq!(
        journal.sload(owner, slots(handle).pos_delta).unwrap().data,
        U256::from(35)
    );
}

#[test]
fn accumulated_pending_deltas_span_the_full_uint256_range() {
    let mut journal = Journal::new(EmptyDB::default());
    let owner = Address::repeat_byte(0x11);
    let handle = Address::with_last_byte(1);
    invoke(
        &mut journal,
        owner,
        &IU256::initCall {
            key: scalar_key(handle),
            min: U256::ZERO,
            max: U256::MAX,
        },
        CallScheme::Call,
        U256::ZERO,
    );
    for delta in [U256::MAX - U256::from(1), U256::from(1)] {
        let output = invoke(
            &mut journal,
            owner,
            &IU256::addCall {
                key: scalar_key(handle),
                delta,
            },
            CallScheme::Call,
            U256::ZERO,
        );
        assert_eq!(output.status, ExitStatus::Return);
    }
    assert_eq!(
        journal.sload(owner, slots(handle).value).unwrap().data,
        U256::ZERO
    );
    assert_eq!(
        journal.sload(owner, slots(handle).pos_delta).unwrap().data,
        U256::MAX
    );
    let output = invoke(
        &mut journal,
        owner,
        &IU256::getCall {
            key: scalar_key(handle),
        },
        CallScheme::StaticCall,
        U256::ZERO,
    );
    assert_eq!(
        U256::abi_decode_validate(&output.output).unwrap(),
        U256::MAX
    );
    for delta in [U256::MAX - U256::from(1), U256::from(1)] {
        let output = invoke(
            &mut journal,
            owner,
            &IU256::subCall {
                key: scalar_key(handle),
                delta,
            },
            CallScheme::Call,
            U256::ZERO,
        );
        assert_eq!(output.status, ExitStatus::Return);
    }
    assert_eq!(
        journal.sload(owner, slots(handle).value).unwrap().data,
        U256::ZERO
    );
    assert_eq!(
        journal.sload(owner, slots(handle).neg_delta).unwrap().data,
        U256::ZERO
    );
    let output = invoke(
        &mut journal,
        owner,
        &IU256::getCall {
            key: scalar_key(handle),
        },
        CallScheme::StaticCall,
        U256::ZERO,
    );
    assert_eq!(
        U256::abi_decode_validate(&output.output).unwrap(),
        U256::ZERO
    );
    assert_eq!(
        journal.sload(owner, slots(handle).value).unwrap().data,
        U256::ZERO
    );
    assert_eq!(
        journal.sload(owner, slots(handle).pos_delta).unwrap().data,
        U256::ZERO
    );
}

#[test]
fn invalid_deltas_leave_scalar_storage_unchanged() {
    let owner = Address::repeat_byte(0x11);
    let handle = Address::with_last_byte(1);
    for (min, max, value, delta) in [
        (
            U256::from(10),
            U256::from(100),
            U256::from(50),
            DeltaOp::Add(U256::from(51)),
        ),
        (
            U256::from(10),
            U256::from(100),
            U256::from(50),
            DeltaOp::Sub(U256::from(41)),
        ),
        (
            U256::from(10),
            U256::from(100),
            U256::ZERO,
            DeltaOp::Add(U256::from(9)),
        ),
        (
            U256::ZERO,
            U256::MAX,
            U256::MAX,
            DeltaOp::Add(U256::from(1)),
        ),
        (
            U256::ZERO,
            U256::MAX,
            U256::ZERO,
            DeltaOp::Sub(U256::from(1)),
        ),
    ] {
        let mut journal = Journal::new(EmptyDB::default());
        invoke(
            &mut journal,
            owner,
            &IU256::initCall {
                key: scalar_key(handle),
                min,
                max,
            },
            CallScheme::Call,
            U256::ZERO,
        );
        journal.sstore(owner, slots(handle).value, value).unwrap();
        let output = invoke_delta(
            &mut journal,
            owner,
            handle,
            delta,
            CallScheme::Call,
            U256::ZERO,
        );
        assert_eq!(output.status, ExitStatus::Revert);
        assert_eq!(
            stored_values(&mut journal, owner, slots(handle)),
            [min, max, value, U256::ZERO, U256::ZERO]
        );
    }
}

#[test]
fn add_and_sub_support_full_uint256_magnitudes() {
    let mut journal = Journal::new(EmptyDB::default());
    let owner = Address::repeat_byte(0x11);
    let handle = Address::with_last_byte(1);
    invoke(
        &mut journal,
        owner,
        &IU256::initCall {
            key: scalar_key(handle),
            min: U256::ZERO,
            max: U256::MAX,
        },
        CallScheme::Call,
        U256::ZERO,
    );
    for (delta, expected) in [
        (DeltaOp::Add(U256::MAX), U256::MAX),
        (DeltaOp::Sub(U256::MAX), U256::ZERO),
    ] {
        let output = invoke_delta(
            &mut journal,
            owner,
            handle,
            delta,
            CallScheme::Call,
            U256::ZERO,
        );
        assert_eq!(output.status, ExitStatus::Return);
        assert!(bool::abi_decode_validate(&output.output).unwrap());
        let output = invoke(
            &mut journal,
            owner,
            &IU256::getCall {
                key: scalar_key(handle),
            },
            CallScheme::StaticCall,
            U256::ZERO,
        );
        assert_eq!(U256::abi_decode_validate(&output.output).unwrap(), expected);
        assert_eq!(
            journal.sload(owner, slots(handle).value).unwrap().data,
            U256::ZERO
        );
        assert_eq!(
            journal.sload(owner, slots(handle).pos_delta).unwrap().data,
            expected
        );
    }
}

#[test]
fn add_and_sub_reject_invalid_call_contexts_without_loading_state() {
    let owner = Address::repeat_byte(0x11);
    for (scheme, value) in [
        (CallScheme::StaticCall, U256::ZERO),
        (CallScheme::CallCodeOrDelegateCall, U256::ZERO),
        (CallScheme::Call, U256::from(1)),
    ] {
        for delta in [DeltaOp::Add(U256::from(1)), DeltaOp::Sub(U256::from(1))] {
            let mut journal = Journal::new(EmptyDB::default());
            let output = invoke_delta(
                &mut journal,
                owner,
                Address::with_last_byte(1),
                delta,
                scheme,
                value,
            );
            assert_eq!(output.status, ExitStatus::Revert);
            assert!(journal.evm_state().is_empty());
        }
    }
}

#[test]
fn add_keeps_callers_and_handles_independent() {
    let mut journal = Journal::new(EmptyDB::default());
    let alice = Address::repeat_byte(0x11);
    let bob = Address::repeat_byte(0x22);
    let first = Address::with_last_byte(1);
    let second = Address::with_last_byte(2);
    let cases = [(alice, first, 10), (alice, second, 20), (bob, first, 30)];
    for (owner, handle, delta) in cases {
        invoke(
            &mut journal,
            owner,
            &IU256::initCall {
                key: scalar_key(handle),
                min: U256::ZERO,
                max: U256::from(100),
            },
            CallScheme::Call,
            U256::ZERO,
        );
        let output = invoke(
            &mut journal,
            owner,
            &IU256::addCall {
                key: scalar_key(handle),
                delta: U256::from(delta),
            },
            CallScheme::Call,
            U256::ZERO,
        );
        assert_eq!(output.status, ExitStatus::Return);
    }
    for (owner, handle, expected) in cases {
        let output = invoke(
            &mut journal,
            owner,
            &IU256::getCall {
                key: scalar_key(handle),
            },
            CallScheme::StaticCall,
            U256::ZERO,
        );
        assert_eq!(
            U256::abi_decode_validate(&output.output).unwrap(),
            U256::from(expected)
        );
    }
}

#[test]
fn add_reverts_with_the_journal_checkpoint() {
    let mut journal = Journal::new(EmptyDB::default());
    let owner = Address::repeat_byte(0x11);
    let handle = Address::with_last_byte(1);
    invoke(
        &mut journal,
        owner,
        &IU256::initCall {
            key: scalar_key(handle),
            min: U256::ZERO,
            max: U256::from(100),
        },
        CallScheme::Call,
        U256::ZERO,
    );
    let checkpoint = journal.checkpoint();
    let output = invoke(
        &mut journal,
        owner,
        &IU256::addCall {
            key: scalar_key(handle),
            delta: U256::from(50),
        },
        CallScheme::Call,
        U256::ZERO,
    );
    assert_eq!(output.status, ExitStatus::Return);
    invoke(
        &mut journal,
        owner,
        &IU256::getCall {
            key: scalar_key(handle),
        },
        CallScheme::StaticCall,
        U256::ZERO,
    );
    assert_eq!(
        journal.sload(owner, slots(handle).value).unwrap().data,
        U256::ZERO
    );
    assert_eq!(
        journal.sload(owner, slots(handle).pos_delta).unwrap().data,
        U256::from(50)
    );
    journal.checkpoint_revert(checkpoint);
    assert_eq!(
        stored_values(&mut journal, owner, slots(handle)),
        [
            U256::ZERO,
            U256::from(100),
            U256::ZERO,
            U256::ZERO,
            U256::ZERO
        ]
    );
}

#[test]
fn evm_sub_returns_true_and_exports_only_the_pending_delta() {
    assert_eq!(
        IU256::addCall::SELECTOR,
        alloy_primitives::keccak256("add(bytes32,uint256)")[..4]
    );
    assert_eq!(
        IU256::subCall::SELECTOR,
        alloy_primitives::keccak256("sub(bytes32,uint256)")[..4]
    );
    let owner = Address::repeat_byte(0x11);
    let handle = Address::with_last_byte(7);
    let mut db = InMemoryDB::default();
    db.insert_account_storage(owner, slots(handle).max, U256::from(100))
        .unwrap();
    db.insert_account_storage(owner, slots(handle).value, U256::from(42))
        .unwrap();
    let mut router = CallRouter::new();
    router
        .register(ApiAddress::U256.address(), U256Handler)
        .unwrap();
    let factory = ArcologyEvmFactory::try_new(router).unwrap();
    let mut evm = factory.create_evm(db, EvmEnv::default());
    let result = evm
        .transact(ArcologyTx::from(TxEnv {
            caller: owner,
            kind: TxKind::Call(ApiAddress::U256.address()),
            data: IU256::subCall {
                key: scalar_key(handle),
                delta: U256::from(2),
            }
            .abi_encode()
            .into(),
            gas_limit: 500_000,
            gas_price: 0,
            ..Default::default()
        }))
        .unwrap();
    assert!(result.result.is_success());
    assert!(bool::abi_decode_validate(result.result.output().unwrap()).unwrap());
    assert_eq!(
        result.state[&owner].storage[&slots(handle).value].present_value(),
        U256::from(42)
    );
    assert_eq!(
        result.state[&owner].storage[&slots(handle).neg_delta].present_value(),
        U256::from(2)
    );
}

#[test]
fn get_returns_caller_scoped_journal_values_for_call_and_staticcall() {
    let mut journal: Journal<EmptyDB> = Journal::new(EmptyDB::default());
    let alice = Address::repeat_byte(0x11);
    let bob = Address::repeat_byte(0x22);
    let first = Address::with_last_byte(1);
    let second = Address::with_last_byte(2);
    let values = [
        (alice, first, U256::from(50)),
        (alice, second, U256::MAX),
        (bob, first, U256::from(30)),
    ];
    {
        let block = BlockEnv::default();
        let cfg: CfgEnv = CfgEnv::default();
        let tx = TxEnv::default();
        let mut internals = EvmInternals::new(&mut journal, &block, &cfg, &tx);
        for (owner, handle, value) in values {
            let state = crdt::Scalar::<U256> {
                value,
                ..Default::default()
            };
            slots(handle)
                .store(&mut internals, owner, &state, &mut Recorder::new(0))
                .unwrap();
        }
    }
    for (owner, handle, expected) in values {
        for scheme in [CallScheme::Call, CallScheme::StaticCall] {
            let output = invoke(
                &mut journal,
                owner,
                &IU256::getCall {
                    key: scalar_key(handle),
                },
                scheme,
                U256::ZERO,
            );
            assert_eq!(output.status, ExitStatus::Return);
            assert_eq!(output.output.len(), 32);
            assert_eq!(U256::abi_decode_validate(&output.output).unwrap(), expected);
            assert_eq!(
                journal.sload(owner, slots(handle).value).unwrap().data,
                expected
            );
        }
    }
}

#[test]
fn get_returns_zero_without_touching_an_uninitialized_scalar() {
    let mut journal = Journal::new(EmptyDB::default());
    let owner = Address::repeat_byte(0x11);
    let output = invoke(
        &mut journal,
        owner,
        &IU256::getCall {
            key: scalar_key(Address::with_last_byte(1)),
        },
        CallScheme::StaticCall,
        U256::ZERO,
    );
    assert_eq!(output.status, ExitStatus::Return);
    assert_eq!(
        U256::abi_decode_validate(&output.output).unwrap(),
        U256::ZERO
    );
    assert!(!journal.evm_state()[&owner].is_touched());
    assert_eq!(journal.evm_state()[&owner].storage.len(), 5);
}

#[test]
fn get_rejects_invalid_call_contexts_without_loading_state() {
    let mut journal: Journal<EmptyDB> = Journal::new(EmptyDB::default());
    let owner = Address::repeat_byte(0x11);
    let api = ApiAddress::U256.address();
    let data = IU256::getCall {
        key: scalar_key(Address::with_last_byte(1)),
    }
    .abi_encode();
    let block = BlockEnv::default();
    let cfg: CfgEnv = CfgEnv::default();
    let tx = TxEnv::default();
    let mut router = CallRouter::new();
    router.register(api, U256Handler).unwrap();
    for (scheme, value, target) in [
        (CallScheme::CallCodeOrDelegateCall, U256::ZERO, api),
        (CallScheme::Call, U256::from(1), api),
        (CallScheme::StaticCall, U256::ZERO, owner),
    ] {
        let input = CallInput {
            gas_params: &GasParams::default(),
            spec: SpecId::default(),
            in_join_phase: false,
            uuids: &Uuids::default(),
            caller: owner,
            target,
            code_address: api,
            value,
            input: &data,
            gas_limit: 500_000,
            scheme,
        };
        let output = {
            let mut internals = EvmInternals::new(&mut journal, &block, &cfg, &tx);
            router
                .dispatch(&input, &mut internals, &mut Recorder::new(0))
                .unwrap()
                .unwrap()
        };
        assert_eq!(output.status, ExitStatus::Revert);
        assert!(journal.evm_state().is_empty());
    }
}

#[test]
fn evm_get_returns_the_callers_stored_scalar_value() {
    assert_eq!(
        IU256::getCall::SELECTOR,
        alloy_primitives::keccak256("get(bytes32)")[..4]
    );
    let owner = Address::repeat_byte(0x11);
    let handle = Address::with_last_byte(7);
    let mut db = InMemoryDB::default();
    db.insert_account_storage(owner, slots(handle).max, U256::from(100))
        .unwrap();
    db.insert_account_storage(owner, slots(handle).value, U256::from(42))
        .unwrap();
    let mut router = CallRouter::new();
    router
        .register(ApiAddress::U256.address(), U256Handler)
        .unwrap();
    let factory = ArcologyEvmFactory::try_new(router).unwrap();
    let mut evm = factory.create_evm(db, EvmEnv::default());
    let result = evm
        .transact(ArcologyTx::from(TxEnv {
            caller: owner,
            kind: TxKind::Call(ApiAddress::U256.address()),
            data: IU256::getCall {
                key: scalar_key(handle),
            }
            .abi_encode()
            .into(),
            gas_limit: 500_000,
            gas_price: 0,
            ..Default::default()
        }))
        .unwrap();
    assert!(result.result.is_success());
    assert_eq!(
        U256::abi_decode_validate(result.result.output().unwrap()).unwrap(),
        U256::from(42)
    );
}

#[test]
fn evm_exports_the_fields_under_the_caller_account() {
    assert_eq!(
        IU256::initCall::SELECTOR,
        alloy_primitives::keccak256("init(bytes32,uint256,uint256)")[..4]
    );
    let mut router = CallRouter::new();
    router
        .register(ApiAddress::U256.address(), U256Handler)
        .unwrap();
    let factory = ArcologyEvmFactory::try_new(router).unwrap();
    let mut evm = factory.create_evm(EmptyDB::default(), EvmEnv::default());
    let owner = Address::repeat_byte(0x11);
    let call = IU256::initCall {
        key: scalar_key(Address::with_last_byte(7)),
        min: U256::ZERO,
        max: U256::from(100),
    };
    let result = evm
        .transact(ArcologyTx::from(TxEnv {
            caller: owner,
            kind: TxKind::Call(ApiAddress::U256.address()),
            data: call.abi_encode().into(),
            gas_limit: 500_000,
            gas_price: 0,
            ..Default::default()
        }))
        .unwrap();
    assert!(result.result.is_success());
    assert_eq!(
        B256::abi_decode_validate(result.result.output().unwrap()).unwrap(),
        call.key
    );
    let keys = key_slots(call.key);
    assert_eq!(
        [
            keys.min,
            keys.max,
            keys.value,
            keys.pos_delta,
            keys.neg_delta
        ]
        .map(|key| result.state[&owner].storage[&key].present_value()),
        [call.min, call.max, U256::ZERO, U256::ZERO, U256::ZERO]
    );
}

fn invoke_i256(
    journal: &mut Journal<EmptyDB>,
    owner: Address,
    call: &impl SolCall,
    scheme: CallScheme,
) -> CallOutput {
    let block = BlockEnv::default();
    let cfg: CfgEnv = CfgEnv::default();
    let tx = TxEnv::default();
    let data = call.abi_encode();
    let input = CallInput {
        gas_params: &GasParams::default(),
        spec: SpecId::default(),
        in_join_phase: false,
        uuids: &Uuids::default(),
        caller: owner,
        target: ApiAddress::I256.address(),
        code_address: ApiAddress::I256.address(),
        value: U256::ZERO,
        input: &data,
        gas_limit: 500_000,
        scheme,
    };
    let mut router = CallRouter::new();
    router
        .register(ApiAddress::I256.address(), I256Handler)
        .unwrap();
    let mut internals = EvmInternals::new(journal, &block, &cfg, &tx);
    router
        .dispatch(&input, &mut internals, &mut Recorder::new(0))
        .unwrap()
        .unwrap()
}

#[test]
fn signed_deltas_cross_zero_without_materializing() {
    let owner = Address::repeat_byte(0x11);
    let key: B256 =
        scalar::KeyCodec::encode(Namespace::I256, scalar::Flag::User, 2, Address::ZERO).into();
    let slots = scalar::Scalar::new(scalar::KeyCodec::derive_key(Namespace::I256, key.into()));
    let mut journal = Journal::new(EmptyDB::default());
    assert_eq!(
        invoke_i256(
            &mut journal,
            owner,
            &II256::initCall {
                key,
                min: I256::unchecked_from(-100),
                max: I256::unchecked_from(100)
            },
            CallScheme::Call
        )
        .status,
        ExitStatus::Return
    );
    for (delta, expected) in [
        (DeltaOp::Sub(U256::from(30)), -30),
        (DeltaOp::Add(U256::from(50)), 20),
    ] {
        let output = match delta {
            DeltaOp::Add(delta) => invoke_i256(
                &mut journal,
                owner,
                &II256::addCall { key, delta },
                CallScheme::Call,
            ),
            DeltaOp::Sub(delta) => invoke_i256(
                &mut journal,
                owner,
                &II256::subCall { key, delta },
                CallScheme::Call,
            ),
        };
        assert_eq!(output.status, ExitStatus::Return);
        let output = invoke_i256(
            &mut journal,
            owner,
            &II256::getCall { key },
            CallScheme::StaticCall,
        );
        assert_eq!(
            I256::abi_decode_validate(&output.output).unwrap(),
            I256::unchecked_from(expected)
        );
        assert_eq!(journal.sload(owner, slots.value).unwrap().data, U256::ZERO);
    }
    assert_eq!(
        journal.sload(owner, slots.pos_delta).unwrap().data,
        U256::from(20)
    );
    assert_eq!(
        journal.sload(owner, slots.neg_delta).unwrap().data,
        U256::ZERO
    );
}

#[test]
fn signed_arithmetic_supports_full_width_magnitudes_and_rejects_overflow() {
    let owner = Address::repeat_byte(0x11);
    let key: B256 =
        scalar::KeyCodec::encode(Namespace::I256, scalar::Flag::User, 2, Address::ZERO).into();
    let slots = scalar::Scalar::new(scalar::KeyCodec::derive_key(Namespace::I256, key.into()));
    let mut journal = Journal::new(EmptyDB::default());
    let block = BlockEnv::default();
    let cfg: CfgEnv = CfgEnv::default();
    let tx = TxEnv::default();
    slots
        .store(
            &mut EvmInternals::new(&mut journal, &block, &cfg, &tx),
            owner,
            &Scalar::<I256> {
                value: I256::MIN,
                ..Default::default()
            },
            &mut Recorder::new(0),
        )
        .unwrap();
    assert_eq!(
        invoke_i256(
            &mut journal,
            owner,
            &II256::addCall {
                key,
                delta: U256::MAX
            },
            CallScheme::Call
        )
        .status,
        ExitStatus::Return
    );
    let output = invoke_i256(
        &mut journal,
        owner,
        &II256::getCall { key },
        CallScheme::StaticCall,
    );
    assert_eq!(
        I256::abi_decode_validate(&output.output).unwrap(),
        I256::MAX
    );
    assert_eq!(
        invoke_i256(
            &mut journal,
            owner,
            &II256::addCall {
                key,
                delta: U256::from(1)
            },
            CallScheme::Call
        )
        .status,
        ExitStatus::Revert
    );
    assert_eq!(
        journal.sload(owner, slots.pos_delta).unwrap().data,
        U256::MAX
    );
    assert_eq!(
        invoke_i256(
            &mut journal,
            owner,
            &II256::subCall {
                key,
                delta: U256::MAX
            },
            CallScheme::Call
        )
        .status,
        ExitStatus::Return
    );
    assert_eq!(
        invoke_i256(
            &mut journal,
            owner,
            &II256::subCall {
                key,
                delta: U256::from(1)
            },
            CallScheme::Call
        )
        .status,
        ExitStatus::Revert
    );
    assert_eq!(
        journal.sload(owner, slots.value).unwrap().data,
        I256::MIN.into_raw()
    );
    assert_eq!(
        journal.sload(owner, slots.pos_delta).unwrap().data,
        U256::ZERO
    );
}

#[test]
fn signed_calls_reject_wrong_keys_bounds_and_call_modes() {
    let owner = Address::repeat_byte(0x11);
    let key: B256 =
        scalar::KeyCodec::encode(Namespace::I256, scalar::Flag::User, 2, Address::ZERO).into();
    for scheme in [CallScheme::StaticCall, CallScheme::CallCodeOrDelegateCall] {
        let mut journal = Journal::new(EmptyDB::default());
        assert_eq!(
            invoke_i256(
                &mut journal,
                owner,
                &II256::initCall {
                    key,
                    min: I256::MIN,
                    max: I256::MAX
                },
                scheme
            )
            .status,
            ExitStatus::Revert
        );
        assert!(journal.evm_state().is_empty());
    }
    let mut journal = Journal::new(EmptyDB::default());
    assert_eq!(
        invoke_i256(
            &mut journal,
            owner,
            &II256::initCall {
                key,
                min: I256::MAX,
                max: I256::MIN
            },
            CallScheme::Call
        )
        .status,
        ExitStatus::Revert
    );
    let unsigned: B256 =
        scalar::KeyCodec::encode(Namespace::U256, scalar::Flag::User, 2, Address::ZERO).into();
    assert!(journal.evm_state().is_empty());
    assert!(!U256Handler.is_valid_slot(key.into()));
    assert!(!I256Handler.is_valid_slot(unsigned.into()));
    assert_eq!(II256::getCall::SELECTOR, IU256::getCall::SELECTOR);
}

#[test]
fn signed_evm_output_keeps_signed_numeric_records_and_rolls_back() {
    let owner = Address::repeat_byte(0x11);
    let key: B256 =
        scalar::KeyCodec::encode(Namespace::I256, scalar::Flag::User, 2, Address::ZERO).into();
    let slots = scalar::Scalar::new(scalar::KeyCodec::derive_key(Namespace::I256, key.into()));
    let mut db = InMemoryDB::default();
    for (slot, value) in [
        (slots.min, I256::MIN.into_raw()),
        (slots.max, I256::MAX.into_raw()),
    ] {
        db.insert_account_storage(owner, slot, value).unwrap();
    }
    let mut router = CallRouter::new();
    router
        .register(ApiAddress::I256.address(), I256Handler)
        .unwrap();
    let factory = ArcologyEvmFactory::try_new(router).unwrap();
    let mut evm = factory.create_evm_with_inspector(db, EvmEnv::default(), Recorder::new(7));
    let result = evm
        .transact(ArcologyTx::from(TxEnv {
            caller: owner,
            kind: TxKind::Call(ApiAddress::I256.address()),
            data: II256::subCall {
                key,
                delta: U256::from(20),
            }
            .abi_encode()
            .into(),
            gas_limit: 500_000,
            gas_price: 0,
            ..Default::default()
        }))
        .unwrap();
    assert!(result.result.is_success());
    let id = ID {
        generation: 2,
        sequence: 3,
        job: 4,
        ..ID::new(0, 7)
    };
    let mut outcome = JobResult::<(), _>::new(id, Ok(result), None, evm.drain_recorder());
    outcome.verdict.decision = crate::orchestrator::resolver::CommitDecision::Accepted;
    let records = outcome.to_records(outcome.id);
    assert!(!records.is_empty());
    assert!(records.iter().all(|record| {
        record.id == outcome.id
            && record.gas_used
                == outcome
                    .result_and_state()
                    .as_ref()
                    .unwrap()
                    .result
                    .tx_gas_used()
            && record.accumulated_gas == 0
    }));
    // The scalar, rebuilt from its slots' current words.
    let word = |key| match records
        .iter()
        .find(|record| record.key == Key::Storage(owner, key))
        .unwrap()
        .data
        .current()
    {
        Status::Value(word) => *word,
        Status::Tag(_) => U256::ZERO,
    };
    let scalar = scalar::Scalar::decode::<I256>(
        [
            slots.min,
            slots.max,
            slots.value,
            slots.pos_delta,
            slots.neg_delta,
        ]
        .map(word),
    )
    .unwrap();
    assert_eq!(
        (scalar.min, scalar.max, scalar.value),
        (I256::MIN, I256::MAX, I256::ZERO)
    );
    assert_eq!(scalar.delta, Some(DeltaOp::Sub(U256::from(20))));

    let mut journal = Journal::new(EmptyDB::default());
    let checkpoint = journal.checkpoint();
    invoke_i256(
        &mut journal,
        owner,
        &II256::initCall {
            key,
            min: I256::MIN,
            max: I256::MAX,
        },
        CallScheme::Call,
    );
    invoke_i256(
        &mut journal,
        owner,
        &II256::subCall {
            key,
            delta: U256::from(20),
        },
        CallScheme::Call,
    );
    journal.checkpoint_revert(checkpoint);
    assert_eq!(
        journal.sload(owner, slots.neg_delta).unwrap().data,
        U256::ZERO
    );
}

fn factory() -> ArcologyEvmFactory {
    let mut router = CallRouter::new();
    router
        .register(ApiAddress::Runtime.address(), RuntimeHandler)
        .unwrap();
    ArcologyEvmFactory::try_new(router).unwrap()
}

fn join_gas_slot(host: Address, selector: [u8; 4]) -> U256 {
    Property::TriggerPrepaidGas.slot(host, selector, 0)
}

fn invoke_runtime(
    journal: &mut Journal<EmptyDB>,
    owner: Address,
    data: &[u8],
    scheme: CallScheme,
) -> CallOutput {
    let input = CallInput {
        gas_params: &GasParams::default(),
        spec: SpecId::default(),
        caller: owner,
        target: ApiAddress::Runtime.address(),
        code_address: ApiAddress::Runtime.address(),
        value: U256::ZERO,
        input: data,
        gas_limit: 500_000,
        scheme,
        in_join_phase: false,
        uuids: &Uuids::default(),
    };
    let block = BlockEnv::default();
    let cfg: CfgEnv = CfgEnv::default();
    let tx = TxEnv::default();
    factory()
        .router()
        .dispatch(
            &input,
            &mut EvmInternals::new(journal, &block, &cfg, &tx),
            &mut Recorder::new(0),
        )
        .unwrap()
        .unwrap()
}

fn constructor(selector: [u8; 4], gas: u64, revert: bool) -> Bytes {
    let data = IRuntime::setJoinableCall {
        selector: selector.into(),
        prepaidGas: gas,
    }
    .abi_encode();
    // Copy the configuration call into memory, invoke_runtime Runtime, then finish deployment.
    let mut code = vec![
        0x60,
        data.len() as u8,
        0x61,
        0,
        0,
        0x60,
        0,
        0x39,
        0x60,
        0,
        0x60,
        0,
        0x60,
        data.len() as u8,
        0x60,
        0,
        0x60,
        0,
        0x60,
        0xa0,
        0x62,
        0x07,
        0xa1,
        0x20,
        0xf1,
        0x50,
    ];
    if revert {
        code.extend_from_slice(&[0x60, 0, 0x60, 0, 0xfd]);
    } else {
        code.extend_from_slice(&[0x60, 0, 0x60, 0, 0x53, 0x60, 1, 0x60, 0, 0xf3]);
    }
    let offset = code.len() as u16;
    code[3..5].copy_from_slice(&offset.to_be_bytes());
    code.extend(data);
    code.into()
}

#[test]
fn constructor_configuration_persists_and_drives_scheduling() {
    let selector = [0x12, 0x34, 0x56, 0x78];
    let factory = factory();
    let mut evm = factory.create_evm(InMemoryDB::default(), EvmEnv::default());
    let result = evm
        .transact(ArcologyTx::from(TxEnv {
            caller: Address::repeat_byte(0x11),
            kind: TxKind::Create,
            data: constructor(selector, 123_456, false),
            gas_limit: 1_000_000,
            gas_price: 0,
            ..Default::default()
        }))
        .unwrap();
    assert!(result.result.is_success());
    let host = result.result.created_address().unwrap();
    let slot = join_gas_slot(host, selector);
    assert_eq!(
        result.state[&host].storage[&slot].present_value(),
        U256::from(123_456)
    );
    assert_ne!(result.state[&host].info.code_hash, KECCAK256_EMPTY);
    let id = ID::new(0, 7);
    let mut accepted = EvmStateCommitter::new_parallel(EmptyDB::default());
    accepted.buffer(id, result.state);
    let db = StateDb::new(accepted.commit().unwrap().into_inner());
    let mut planner = planner::Greedy::new(db, Default::default());
    for (gas, expected) in [(123_456, true), (0, false)] {
        planner.db.write(host, slot, U256::from(gas)).unwrap();
        let scheduled = planner
            .plan([Job::new(
                ID::new(0, 7),
                (
                    TxEnv {
                        caller: Address::repeat_byte(0x22),
                        kind: TxKind::Call(host),
                        data: selector.to_vec().into(),
                        ..Default::default()
                    },
                    (),
                ),
            )])
            .unwrap();
        assert_eq!(
            scheduled.generations[0].sequences[0].jobs[0]
                .meta
                .in_join_phase,
            expected
        );
    }
}

#[test]
fn configuration_is_owned_by_the_child_in_create_and_create2() {
    let parent = Address::repeat_byte(0x33);
    let selector = [1, 2, 3, 4];
    for create2 in [false, true] {
        let child = constructor(selector, u64::MAX, false);
        let mut code = vec![0x61, 0, 0, 0x61, 0, 0, 0x60, 0, 0x39];
        code[1..3].copy_from_slice(&(child.len() as u16).to_be_bytes());
        if create2 {
            code.extend_from_slice(&[0x60, 0x42]);
        }
        code.push(0x61);
        code.extend_from_slice(&(child.len() as u16).to_be_bytes());
        code.extend_from_slice(&[
            0x60,
            0,
            0x60,
            0,
            if create2 { 0xf5 } else { 0xf0 },
            0x60,
            0,
            0x52,
            0x60,
            32,
            0x60,
            0,
            0xf3,
        ]);
        let offset = code.len() as u16;
        code[4..6].copy_from_slice(&offset.to_be_bytes());
        code.extend_from_slice(&child);
        let code = Bytecode::new_raw(code.into());
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            parent,
            AccountInfo {
                code_hash: code.hash_slow(),
                code: Some(code),
                ..Default::default()
            },
        );
        let factory = factory();
        let mut evm = factory.create_evm(db, EvmEnv::default());
        let result = evm
            .transact(ArcologyTx::from(TxEnv {
                caller: Address::repeat_byte(0x11),
                kind: TxKind::Call(parent),
                gas_limit: 1_000_000,
                gas_price: 0,
                ..Default::default()
            }))
            .unwrap();
        assert!(result.result.is_success());
        let child = Address::from_word(B256::from_slice(result.result.output().unwrap()));
        assert_ne!(child, Address::ZERO);
        assert_eq!(
            result.state[&child].storage[&join_gas_slot(child, selector)].present_value(),
            U256::from(u64::MAX)
        );
        assert!(
            !result.state[&parent]
                .storage
                .contains_key(&join_gas_slot(parent, selector))
        );
    }
}

#[test]
fn reverting_deployment_removes_joinable_configuration() {
    let factory = factory();
    let mut evm = factory.create_evm(InMemoryDB::default(), EvmEnv::default());
    let result = evm
        .transact(ArcologyTx::from(TxEnv {
            caller: Address::repeat_byte(0x11),
            kind: TxKind::Create,
            data: constructor([1, 2, 3, 4], 123, true),
            gas_limit: 1_000_000,
            gas_price: 0,
            ..Default::default()
        }))
        .unwrap();
    assert!(!result.result.is_success());
    assert!(result.state.values().all(|account| {
        account
            .storage
            .values()
            .all(|slot| slot.present_value().is_zero() && !slot.is_changed())
    }));
}

#[test]
fn registration_rejects_eoas_deployed_code_and_indirect_or_static_calls() {
    let owner = Address::repeat_byte(0x11);
    let data = IRuntime::setJoinableCall {
        selector: [1, 2, 3, 4].into(),
        prepaidGas: 123,
    }
    .abi_encode();
    for (local, deployed, scheme) in [
        (false, false, CallScheme::Call),
        (true, true, CallScheme::Call),
        (true, false, CallScheme::StaticCall),
        (true, false, CallScheme::CallCodeOrDelegateCall),
    ] {
        let mut journal = Journal::new(EmptyDB::default());
        let mut account = Account::default().with_created_mark();
        if local {
            account.mark_created_locally();
        }
        if deployed {
            let code = Bytecode::new_raw(Bytes::from_static(&[0]));
            account.info.code_hash = code.hash_slow();
            account.info.code = Some(code);
        }
        journal.evm_state_mut().insert(owner, account);
        assert_eq!(
            invoke_runtime(&mut journal, owner, &data, scheme).status,
            ExitStatus::Revert
        );
        assert!(journal.evm_state()[&owner].storage.is_empty());
    }
}

#[test]
fn set_sequential_marks_a_function_only_from_its_constructor_for_a_base_fee_and_an_sstore() {
    let owner = Address::repeat_byte(0x11);
    let selector = [1, 2, 3, 4];
    let data = IRuntime::setSequentialCall {
        selector: selector.into(),
    }
    .abi_encode();
    let slot = Property::Sequential.slot(owner, selector, 0);
    for (local, deployed, scheme, status) in [
        (true, false, CallScheme::Call, ExitStatus::Return),
        (false, false, CallScheme::Call, ExitStatus::Revert),
        (true, true, CallScheme::Call, ExitStatus::Revert),
        (true, false, CallScheme::StaticCall, ExitStatus::Revert),
        (
            true,
            false,
            CallScheme::CallCodeOrDelegateCall,
            ExitStatus::Revert,
        ),
    ] {
        let mut journal = Journal::new(EmptyDB::default());
        let mut account = Account::default().with_created_mark();
        if local {
            account.mark_created_locally();
        }
        if deployed {
            let code = Bytecode::new_raw(Bytes::from_static(&[0]));
            account.info.code_hash = code.hash_slow();
            account.info.code = Some(code);
        }
        journal.evm_state_mut().insert(owner, account);
        let output = invoke_runtime(&mut journal, owner, &data, scheme);
        assert_eq!(output.status, status);
        let storage = &journal.evm_state()[&owner].storage;
        if status == ExitStatus::Return {
            // A cold SSTORE of the setting from 0 to 1.
            let sstore = 22_100;
            assert_eq!(
                output.gas_used,
                planner::Surcharge::sequential_base_fee() + sstore
            );
            assert_eq!(storage[&slot].present_value(), U256::from(1));
            assert_eq!(storage.len(), 1);
        } else {
            assert!(storage.is_empty());
        }
    }
}

#[test]
fn function_settings_are_independent_and_malformed_calls_do_not_write() {
    let owner = Address::repeat_byte(0x11);
    let mut journal = Journal::new(EmptyDB::default());
    let mut account = Account::default();
    account.mark_created_locally();
    journal.evm_state_mut().insert(owner, account);
    for (selector, gas) in [([1, 2, 3, 4], 123), ([5, 6, 7, 8], 456), ([1, 2, 3, 4], 0)] {
        let data = IRuntime::setJoinableCall {
            selector: selector.into(),
            prepaidGas: gas,
        }
        .abi_encode();
        assert_eq!(
            invoke_runtime(&mut journal, owner, &data, CallScheme::Call).status,
            ExitStatus::Return
        );
    }
    assert_eq!(
        journal.evm_state()[&owner].storage[&join_gas_slot(owner, [1, 2, 3, 4])].present_value(),
        U256::ZERO
    );
    assert_eq!(
        journal.evm_state()[&owner].storage[&join_gas_slot(owner, [5, 6, 7, 8])].present_value(),
        U256::from(456)
    );
    for data in [
        vec![],
        vec![0xff; 4],
        IRuntime::setJoinableCall::SELECTOR.to_vec(),
    ] {
        assert_eq!(
            invoke_runtime(&mut journal, owner, &data, CallScheme::Call).status,
            ExitStatus::Revert
        );
    }
    assert_eq!(journal.evm_state()[&owner].storage.len(), 2);
}

#[test]
fn execution_phase_is_evm_local_and_reset_after_each_transaction() {
    let owner = Address::repeat_byte(0x11);
    let nested = Address::repeat_byte(0x22);
    let code = Bytecode::new_raw(Bytes::from_static(&[
        0x36, 0x60, 0, 0x60, 0, 0x37, 0x60, 32, 0x60, 0, 0x36, 0x60, 0, 0x60, 0xa0, 0x61, 0xff,
        0xff, 0xfa, 0x50, 0x60, 32, 0x60, 0, 0xf3,
    ]));
    // `nested` forwards the call to the hook from a function declared joinable.
    let db = || {
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            nested,
            AccountInfo {
                code_hash: code.hash_slow(),
                code: Some(code.clone()),
                ..Default::default()
            },
        );
        db.insert_account_storage(
            nested,
            Property::TriggerPrepaidGas.slot(nested, [0; 4], 0),
            U256::from(1),
        )
        .unwrap();
        db
    };
    let factory = factory();
    let mut left = factory.create_evm(db(), EvmEnv::default());
    let mut right = factory.create_evm(db(), EvmEnv::default());
    left.set_in_join_phase(false);
    for (use_left, expected) in [(false, true), (true, false), (true, true)] {
        let evm = if use_left { &mut left } else { &mut right };
        let result = evm
            .transact(ArcologyTx::from(TxEnv {
                caller: owner,
                kind: TxKind::Call(nested),
                data: IRuntime::inJoinPhaseCall {
                    selector: Default::default(),
                }
                .abi_encode()
                .into(),
                gas_limit: 500_000,
                gas_price: 0,
                ..Default::default()
            }))
            .unwrap();
        assert!(result.result.is_success());
        assert_eq!(
            bool::abi_decode_validate(result.result.output().unwrap()).unwrap(),
            expected
        );
    }
}

#[test]
fn a_joinable_function_joins_unless_it_runs_as_a_planned_trigger() {
    let owner = Address::repeat_byte(0x11);
    let (outer, nested) = (Address::repeat_byte(0x33), Address::repeat_byte(0x22));
    let joinable = [1, 2, 3, 4];
    // Forwards its calldata to `to` with STATICCALL and returns the 32-byte answer.
    let forward = |to: Address| {
        let mut code = vec![
            0x36, 0x60, 0, 0x60, 0, 0x37, 0x60, 32, 0x60, 0, 0x36, 0x60, 0, 0x73,
        ];
        code.extend_from_slice(to.as_slice());
        code.extend_from_slice(&[0x61, 0xff, 0xff, 0xfa, 0x50, 0x60, 32, 0x60, 0, 0xf3]);
        Bytecode::new_raw(code.into())
    };
    let mut db = InMemoryDB::default();
    for (address, code) in [
        (outer, forward(nested)),
        (nested, forward(ApiAddress::Runtime.address())),
    ] {
        db.insert_account_info(
            address,
            AccountInfo {
                code_hash: code.hash_slow(),
                code: Some(code),
                ..Default::default()
            },
        );
    }
    db.insert_account_storage(
        nested,
        Property::TriggerPrepaidGas.slot(nested, joinable, 0),
        U256::from(1),
    )
    .unwrap();
    let mut evm = factory().create_evm(db, EvmEnv::default());

    // However deep it is called, only a joinable function joins, and not in a planned trigger.
    for (joins, selector, expected) in [
        (true, joinable, true),
        (false, joinable, false),
        (true, [5, 6, 7, 8], false),
        (false, [5, 6, 7, 8], false),
    ] {
        evm.set_in_join_phase(joins);
        let result = evm
            .transact(ArcologyTx::from(TxEnv {
                caller: owner,
                kind: TxKind::Call(outer),
                data: IRuntime::inJoinPhaseCall {
                    selector: selector.into(),
                }
                .abi_encode()
                .into(),
                gas_limit: 500_000,
                gas_price: 0,
                ..Default::default()
            }))
            .unwrap();
        assert!(result.result.is_success());
        assert_eq!(
            bool::abi_decode_validate(result.result.output().unwrap()).unwrap(),
            expected,
            "joins {joins}, selector {selector:?}"
        );
    }
}

/// The gas a U256 call as `owner` uses and refunds.
fn gas(journal: &mut Journal<EmptyDB>, owner: Address, call: &impl SolCall) -> (u64, i64) {
    let output = invoke(journal, owner, call, CallScheme::Call, U256::ZERO);
    (output.gas_used, output.gas_refunded)
}

#[test]
fn scalar_calls_cost_their_words_like_solidity_storage() {
    let mut journal = Journal::new(EmptyDB::default());
    let owner = Address::repeat_byte(0x11);
    let key = B256::repeat_byte(1);
    let init = IU256::initCall {
        key,
        min: U256::ZERO,
        max: U256::from(100),
    };
    let add = IU256::addCall {
        key,
        delta: U256::from(5),
    };
    let sub = IU256::subCall {
        key,
        delta: U256::from(10),
    };
    let get = IU256::getCall { key };

    // The bounds: min stays 0 (an unchanged cold SSTORE), max goes 0 → 100 cold.
    assert_eq!(gas(&mut journal, owner, &init), (2_200 + 22_100, 0));
    // The Value word, which init touched: 0 → 5 warm, then dirty, then back to 0 for a refund.
    assert_eq!(gas(&mut journal, owner, &add), (20_000, 0));
    assert_eq!(gas(&mut journal, owner, &add), (100, 0));
    assert_eq!(gas(&mut journal, owner, &sub), (100, 19_900));
    assert_eq!(gas(&mut journal, owner, &get), (100, 0));
    journal.commit_tx();
    assert_eq!(gas(&mut journal, owner, &get), (2_100, 0));
}

/// Each `uuid` call in a transaction gets the next ID of its seed, priced as a two-word KECCAK256,
/// and records no access.
#[test]
fn uuid_hands_out_a_new_id_per_call_without_touching_state() {
    let seed = B256::repeat_byte(7);
    let uuids = Uuids::new(seed);
    let mut journal: Journal<EmptyDB> = Journal::new(EmptyDB::default());
    let block = BlockEnv::default();
    let cfg: CfgEnv = CfgEnv::default();
    let tx = TxEnv::default();
    let mut recorder = Recorder::new(0);
    let data = IRuntime::uuidCall {}.abi_encode();
    let factory = factory();
    let mut call = || {
        let input = CallInput {
            gas_params: &GasParams::default(),
            spec: SpecId::default(),
            caller: Address::with_last_byte(0x42),
            target: ApiAddress::Runtime.address(),
            code_address: ApiAddress::Runtime.address(),
            value: U256::ZERO,
            input: &data,
            gas_limit: 500_000,
            scheme: CallScheme::Call,
            in_join_phase: true,
            uuids: &uuids,
        };
        factory
            .router()
            .dispatch(
                &input,
                &mut EvmInternals::new(&mut journal, &block, &cfg, &tx),
                &mut recorder,
            )
            .unwrap()
            .unwrap()
    };

    let first = call();
    let second = call();

    let expected = Uuids::new(seed);
    assert_eq!(first.status, ExitStatus::Return);
    assert_eq!(first.gas_used, 42);
    assert_eq!(first.output.as_ref(), expected.next().as_slice());
    assert_eq!(second.output.as_ref(), expected.next().as_slice());
    assert!(recorder.drain().is_empty());
}
