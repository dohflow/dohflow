//! A new account's opening balance is a calendar-day entry (personal-cfo-fvanf; ADR 0021):
//! midnight UTC of the household-local date of the command's `issued_at`, so it sits before the
//! entries typed for that day after the account was created, and every running balance holds it.
//!
//! Every instant and id is fixed: nothing here reads the clock or the machine's zone.

mod common;

use chrono::{DateTime, NaiveDate, Utc};
use common::KEY;
use core_ledger::{Account, AccountFlags, AccountId, CashflowRole, LedgerAccountId, TransactionId};
use core_money::{Currency, Money};
use db_worker::{
    ActorType, CommandMeta, DbWorker, IssuedAt, TransactionPageQuery, TransactionRow,
    TransactionSortOrder, WriteCommand,
};
use uuid::Uuid;

fn u(n: u128) -> Uuid {
    Uuid::from_u128(0x0198_c2c1_5f0a_7c3d_8a4e_9b1d_0000_0000 + n)
}
fn usd(minor: i64) -> Money {
    Money::new(minor, Currency::Usd)
}
fn utc(month: u32, day: u32, hour: u32, minute: u32) -> DateTime<Utc> {
    NaiveDate::from_ymd_opt(2026, month, day)
        .unwrap()
        .and_hms_opt(hour, minute, 0)
        .unwrap()
        .and_utc()
}

/// Command ids rise with `n`, as the time-ordered ids of real commands do.
fn meta(n: u128, issued_at: DateTime<Utc>) -> CommandMeta {
    CommandMeta {
        command_id: u(1_000 + n),
        correlation_id: u(2_000 + n),
        causation_id: None,
        actor_type: ActorType::User,
        actor_id: "tester".to_owned(),
        idempotency_key: format!("00000000-0000-4000-8000-{:012x}", 3_000 + n),
        issued_at: IssuedAt::from_unix_micros(issued_at.timestamp_micros()),
    }
}

fn vault(timezone: Option<&str>) -> (tempfile::TempDir, DbWorker) {
    let dir = tempfile::tempdir().unwrap();
    let worker = DbWorker::open(dir.path().join("v.vault"), KEY).unwrap();
    if let Some(timezone) = timezone {
        worker
            .dispatch(
                meta(1, utc(12, 1, 12, 0)),
                WriteCommand::SetHouseholdTimezone {
                    timezone: timezone.to_owned(),
                },
            )
            .unwrap();
    }
    (dir, worker)
}

fn create_account(worker: &DbWorker, issued_at: DateTime<Utc>, opening: Option<i64>) -> AccountId {
    let account = AccountId::from_uuid(u(1));
    worker
        .dispatch(
            meta(2, issued_at),
            WriteCommand::CreateAccount {
                account: Box::new(Account::new(
                    account,
                    LedgerAccountId::from_uuid(u(501)),
                    "Checking",
                    CashflowRole::LiquidCash,
                    Currency::Usd,
                    AccountFlags::default(),
                )),
                opening_balance: opening.map(usd),
            },
        )
        .unwrap();
    account
}

fn page(worker: &DbWorker, account: AccountId, sort: TransactionSortOrder) -> Vec<TransactionRow> {
    worker
        .transaction_page(&TransactionPageQuery {
            account_ids: vec![account],
            with_balances: true,
            sort,
            limit: 50,
            ..TransactionPageQuery::default()
        })
        .unwrap()
        .rows
}

/// The one row of a vault whose only transaction is the opening.
fn only_row(worker: &DbWorker, account: AccountId) -> TransactionRow {
    let mut rows = page(worker, account, TransactionSortOrder::OldestFirst);
    assert_eq!(rows.len(), 1);
    rows.remove(0)
}

fn posting_dates(worker: &DbWorker, transaction: TransactionId) -> Vec<String> {
    let conn = worker.read_connection().unwrap();
    let mut stmt = conn
        .prepare("SELECT posting_date FROM ledger_postings WHERE transaction_id = ?1")
        .unwrap();
    stmt.query_map([transaction.as_uuid()], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn an_evening_opening_takes_the_household_day_and_every_running_balance_holds_it() {
    let (_dir, worker) = vault(Some("America/Los_Angeles"));
    // Dec 29, 8:15 pm in Los Angeles.
    let account = create_account(&worker, utc(12, 30, 4, 15), Some(125_000));
    for (n, issued_at, day, minor) in [
        (3, utc(12, 30, 4, 20), 29, -4_235),
        (4, utc(12, 30, 4, 25), 29, -1_180),
        (5, utc(12, 30, 18, 0), 30, 250_000),
        (6, utc(12, 30, 18, 5), 30, -3_055),
    ] {
        worker
            .dispatch(
                meta(n, issued_at),
                WriteCommand::RecordTransaction {
                    transaction_id: TransactionId::from_uuid(u(100 + n)),
                    account_id: account,
                    amount: usd(minor),
                    occurred_at: utc(12, day, 0, 0),
                },
            )
            .unwrap();
    }

    let oldest_first = page(&worker, account, TransactionSortOrder::OldestFirst);
    let shown: Vec<(i64, Option<i64>)> = oldest_first
        .iter()
        .map(|row| (row.amount.minor_units(), row.balance_after_minor))
        .collect();
    assert_eq!(
        shown,
        [
            (125_000, Some(125_000)),
            (-4_235, Some(120_765)),
            (-1_180, Some(119_585)),
            (250_000, Some(369_585)),
            (-3_055, Some(366_530)),
        ]
    );
    let mut newest_first = page(&worker, account, TransactionSortOrder::NewestFirst);
    newest_first.reverse();
    assert_eq!(newest_first, oldest_first);

    let opening = &oldest_first[0];
    assert_eq!(opening.occurred_at, utc(12, 29, 0, 0));
    assert_eq!(
        posting_dates(&worker, opening.transaction_id),
        ["2026-12-29", "2026-12-29"]
    );
}

#[test]
fn a_vault_whose_zone_was_never_set_dates_the_opening_by_the_utc_day() {
    let (_dir, worker) = vault(None);
    let account = create_account(&worker, utc(12, 30, 4, 15), Some(125_000));
    assert_eq!(only_row(&worker, account).occurred_at, utc(12, 30, 0, 0));
}

#[test]
fn east_of_utc_the_opening_takes_the_household_day_ahead_of_the_utc_day() {
    let (_dir, worker) = vault(Some("Pacific/Auckland"));
    // Dec 30, 9:00 am in Auckland.
    let account = create_account(&worker, utc(12, 29, 20, 0), Some(125_000));
    assert_eq!(only_row(&worker, account).occurred_at, utc(12, 30, 0, 0));
}

#[test]
fn no_opening_or_a_zero_opening_writes_no_transaction() {
    for opening in [None, Some(0)] {
        let (_dir, worker) = vault(Some("America/Los_Angeles"));
        create_account(&worker, utc(12, 30, 4, 15), opening);
        let transactions: i64 = worker
            .read_connection()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM ledger_transactions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(transactions, 0, "{opening:?}");
    }
}
