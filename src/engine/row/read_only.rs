// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0

//! Which opcodes a program from outside this crate may use
//! ([`super::RowEngine::run_program`]).

use crate::vm::row::program::Opcode;

/// Whether `opcode` leaves databases, schemas and the transaction state as
/// they are. The match names every opcode, so a new one does not compile
/// until it is placed on one side.
pub(super) fn is_read_only(opcode: Opcode) -> bool {
    use Opcode as O;
    match opcode {
        // control
        O::Init | O::Goto | O::Once | O::BeginSubrtn | O::Gosub | O::Return | O::Halt
        | O::InitCoroutine | O::Yield | O::EndCoroutine
        | O::IfNot | O::IfNotZero | O::IfPos | O::DecrJumpZero | O::Compare | O::Jump
        | O::IsNull | O::NotNull | O::MustBeInt | O::OffsetLimit
        // cursors: the `*Insert` and `FilterAdd` ones fill ephemeral cursors
        | O::OpenRead | O::OpenEphemeral | O::OpenDup | O::OpenPseudo | O::Rewind | O::Last
        | O::Next | O::Column | O::Rowid | O::SeekRowid | O::NullRow | O::Sequence
        | O::Window
        | O::Found | O::IdxInsert | O::Filter | O::FilterAdd | O::IdxLE | O::Count
        | O::NoConflict | O::SeekIndexEq | O::IdxRowid | O::SeekIndexGE
        | O::IdxCompareGT | O::IdxCompareGE | O::IdxRewind | O::IdxLast | O::IdxNext
        | O::IdxPrev | O::AutoIndexInsert | O::AutoIndexSeek | O::AutoIndexRowid
        | O::AutoIndexNext
        // values
        | O::Eq | O::Ge | O::Gt | O::Le | O::Lt | O::RealAffinity | O::Affinity | O::Add | O::Subtract
        | O::Multiply | O::Divide | O::Remainder | O::Not | O::BitAnd | O::BitOr
        | O::ShiftLeft | O::ShiftRight | O::BitNot | O::Concat | O::Cast | O::Function
        | O::Integer | O::Int64 | O::Real | O::Blob | O::Null | O::String8 | O::Variable
        | O::MakeRecord | O::ResultRow | O::Copy
        // aggregates, sorter, hash aggregation
        | O::AggStep | O::AggFinal | O::AggReset | O::SorterOpen | O::SorterInsert
        | O::SorterSort | O::SorterNext | O::SorterData | O::Sort | O::HashAggOpen
        | O::HashAggFind | O::HashAggStep | O::HashAggRewind | O::HashAggData
        | O::HashAggNext => true,
        O::Transaction
        | O::AutoCommit
        | O::SetJournalMode
        | O::IntegrityCheck
        | O::Synchronous
        | O::Checkpoint
        | O::WalAutocheckpoint
        | O::OpenWrite
        | O::Delete
        | O::Insert
        | O::Update
        | O::NewRowid
        | O::IdxDelete
        | O::CreateTable
        | O::DropTable
        | O::CreateIndex
        | O::DropIndex
        | O::CreateView
        | O::DropView
        | O::Analyze => false,
    }
}
