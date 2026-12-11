use super::*;
use crate::execution::set;
use alloy_evm::revm::{
    context_interface::result::{ExecutionResult, Output, ResultGas, SuccessReason},
    state::{AccountInfo, EvmStorageSlot},
};
use alloy_primitives::Bytes;

#[test]
fn zero_deletes_only_ordinary_evm_slots() {
    use crate::{namespace::Namespace, orchestrator::meta::MetaFieldId as MetaProperty};

    let owner = Address::with_last_byte(1);
    let slots = [
        (U256::ZERO, true),
        (
            scalar::KeyCodec::encode(
                Namespace::U256,
                scalar::Flag::User,
                scalar::Property::PosDelta as u8,
                Address::ZERO,
            ),
            false,
        ),
        (
            scalar::KeyCodec::encode(
                Namespace::I256,
                scalar::Flag::User,
                scalar::Property::NegDelta as u8,
                Address::ZERO,
            ),
            false,
        ),
        (
            MetaProperty::TriggerPrepaidGas.slot(owner, [0; 4], 0),
            false,
        ),
    ];
    let mut account = Account::from(AccountInfo::default().with_nonce(1));
    for &(slot, _) in &slots {
        account.storage.insert(
            slot,
            EvmStorageSlot::new_changed(U256::from(2), U256::ZERO, Default::default()),
        );
    }
    let job = JobResult::<()>::new(
        ID::new(0, 0),
        Ok(ResultAndState::new(
            ExecutionResult::Success {
                reason: SuccessReason::Stop,
                gas: ResultGas::default(),
                logs: Vec::new(),
                output: Output::Call(Bytes::new()),
            },
            EvmState::from_iter([(owner, account)]),
        )),
        None,
        Vec::new(),
    );
    let records = job.to_records(job.id);
    for (slot, deleted) in slots {
        let record = records
            .iter()
            .find(|record| record.key == Key::Storage(owner, slot))
            .unwrap();
        assert_eq!(
            matches!(record.data.current(), Status::Tag(Tag::Deleted)),
            deleted
        );
        assert_eq!(record.data.operations.removes.count(), u32::from(deleted));
        assert_eq!(record.data.operations.deltas.count(), u32::from(!deleted));
    }
}

#[test]
fn rejected_result_is_built_on_demand_from_original_accounts() {
    let sender = Address::with_last_byte(1);
    let recipient = Address::with_last_byte(2);
    let mut sender_account = Account::from(AccountInfo {
        balance: U256::from(100),
        ..Default::default()
    });
    sender_account.info.nonce = 1;
    sender_account.info.balance = U256::from(50);
    sender_account.storage.insert(
        U256::ZERO,
        EvmStorageSlot::new_changed(U256::ZERO, U256::from(1), Default::default()),
    );
    let recipient_account = Account::from(AccountInfo {
        balance: U256::from(20),
        ..Default::default()
    });
    let result = ExecutionResult::Success {
        reason: SuccessReason::Stop,
        gas: ResultGas::default().with_total_gas_spent(21_000),
        logs: Vec::new(),
        output: Output::Call(Bytes::new()),
    };
    let mut job = JobResult::<()>::new(
        ID::new(0, 0),
        Ok(ResultAndState::new(
            result,
            EvmState::from_iter([(sender, sender_account), (recipient, recipient_account)]),
        )),
        None,
        Vec::new(),
    );
    job.sender = sender;
    job.fee = U256::from(10);
    job.fee_recipients = vec![(sender, U256::from(2)), (recipient, U256::from(8))];
    assert!(
        matches!(job.result_and_state(), Err(error) if error.to_string().contains("pending verdict"))
    );
    job.verdict.decision = CommitDecision::Accepted;
    assert_eq!(
        job.result_and_state().as_ref().unwrap().state[&sender]
            .info
            .balance,
        U256::from(50)
    );

    job.verdict.decision = CommitDecision::Rejected;
    let executed = job.result_and_state().as_ref().unwrap();
    assert_eq!(executed.result.tx_gas_used(), 21_000);
    assert_eq!(executed.state[&sender].info.balance, U256::from(92));
    assert_eq!(executed.state[&sender].info.nonce, 1);
    assert!(executed.state[&sender].storage.is_empty());
    assert_eq!(executed.state[&recipient].info.balance, U256::from(28));

    job.fee = U256::from(11);
    assert_eq!(
        job.result_and_state().as_ref().unwrap().state[&sender]
            .info
            .balance,
        U256::from(91)
    );
    job.fee = U256::from(101);
    assert!(job.result_and_state().is_err());
    job.verdict.decision = CommitDecision::Accepted;
    assert_eq!(
        job.result_and_state().as_ref().unwrap().state[&sender]
            .info
            .balance,
        U256::from(50)
    );
}

#[test]
fn rejected_execution_error_is_preserved() {
    let mut job = JobResult::<()>::new(
        ID::new(0, 0),
        Err(BlockExecutionError::msg("execution failed")),
        None,
        Vec::new(),
    );
    job.verdict.decision = CommitDecision::Rejected;
    assert_eq!(
        job.result_and_state().as_ref().unwrap_err().to_string(),
        "execution failed"
    );
}

#[test]
fn scalar_value_records_carry_the_combined_scalar_and_ordinary_slots_carry_their_written_data() {
    use crate::{crdt::state::DeltaOp, execution::Recorder, namespace::Namespace};

    let original = [0, 100, 42, 0, 0];
    let current = [0, 100, 42, 5, 0];
    let slots = scalar::Scalar::new(scalar::KeyCodec::encode(
        Namespace::U256,
        scalar::Flag::User,
        scalar::Property::Value as u8,
        Address::ZERO,
    ));
    let mut account = Account::default().with_touched_mark();
    for ((key, original), current) in [
        slots.min,
        slots.max,
        slots.value,
        slots.pos_delta,
        slots.neg_delta,
    ]
    .into_iter()
    .zip(original)
    .zip(current)
    {
        account.storage.insert(
            key,
            EvmStorageSlot::new_changed(
                U256::from(original),
                U256::from(current),
                Default::default(),
            ),
        );
    }
    account.storage.insert(
        U256::from(7),
        EvmStorageSlot::new_changed(U256::from(10), U256::from(11), Default::default()),
    );
    let mut reads = Recorder::new(7);
    reads.log_read(Key::Storage(Address::ZERO, slots.value));
    let job = JobResult::<()>::new(
        ID::new(0, 7),
        Ok(ResultAndState::new(
            ExecutionResult::Success {
                reason: SuccessReason::Stop,
                gas: ResultGas::default(),
                logs: Vec::new(),
                output: Output::Call(Bytes::new()),
            },
            EvmState::from_iter([(Address::ZERO, account)]),
        )),
        None,
        reads.drain(),
    );

    let records = job.to_records(job.id);
    assert_eq!(records.len(), 7); // Account, five scalar slots, and the ordinary slot.
    let scalar = &records
        .iter()
        .find(|record| record.key == Key::Storage(Address::ZERO, slots.value))
        .unwrap()
        .data;
    assert_eq!(scalar.operations.reads.count(), 1);
    assert_eq!(scalar.operations.deltas.count(), 1);
    assert_eq!(scalar.operations.removes.count(), 0);
    assert_eq!(scalar.original(), &Status::Value(U256::from(42)));
    // The scalar, rebuilt from its slots' current words.
    let word = |key| match records
        .iter()
        .find(|record| record.key == Key::Storage(Address::ZERO, key))
        .unwrap()
        .data
        .current()
    {
        Status::Value(word) => *word,
        Status::Tag(_) => U256::ZERO,
    };
    let value = scalar::Scalar::decode::<U256>(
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
        (value.min, value.max, value.value, value.delta),
        (
            U256::ZERO,
            U256::from(100),
            U256::from(42),
            Some(DeltaOp::Add(U256::from(5)))
        )
    );
    let ordinary = &records
        .iter()
        .find(|record| record.key == Key::Storage(Address::ZERO, U256::from(7)))
        .unwrap()
        .data;
    assert_eq!(ordinary.operations.writes.count(), 1);
    // A write carries its data.
    assert_eq!(ordinary.current(), &Status::Value(U256::from(11)));
}

#[test]
fn ordinary_slot_records_conflict_unless_they_leave_the_same_data() {
    use crate::orchestrator::resolver::{Checker, ConflictDetector};

    // Records of a job in sequence `sequence` changing ordinary slot 7 from 10 to `after`.
    let job = |sequence: u64, after: u64| {
        let mut account = Account::default().with_touched_mark();
        account.storage.insert(
            U256::from(7),
            EvmStorageSlot::new_changed(U256::from(10), U256::from(after), Default::default()),
        );
        let id = ID {
            sequence,
            ..ID::new(0, sequence)
        };
        let state = EvmState::from_iter([(Address::ZERO, account)]);
        JobResult::<()>::new(
            id,
            Ok(ResultAndState::new(
                ExecutionResult::Success {
                    reason: SuccessReason::Stop,
                    gas: ResultGas::default(),
                    logs: Vec::new(),
                    output: Output::Call(Bytes::new()),
                },
                state,
            )),
            None,
            Vec::new(),
        )
        .to_records(id)
    };
    // The same data, different data, a removal against a write either way, and two removals.
    let cases = [(11, 11, 0), (11, 12, 1), (0, 11, 1), (11, 0, 1), (0, 0, 0)];
    for (first, second, rejected) in cases {
        let mut detector = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
        detector.import(job(1, first));
        detector.import(job(2, second));
        let verdicts = detector.check();
        let rejections = verdicts
            .iter()
            .filter(|verdict| verdict.decision == CommitDecision::Rejected)
            .count();
        assert_eq!(rejections, rejected, "{first} and {second}");
    }
}
