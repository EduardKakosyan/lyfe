//! Money as the apps see it: a month of spending by category, the entries
//! behind it, the accounts they came from, and the owner's say on what an
//! entry or a payee is; what everything comes to and what the investments
//! are in; and how far off financial independence is.

use axum::extract::Query;

use super::*;
use crate::money::fire::{self, FireView, Plan};
use crate::money::ledger::{self, Choice, Month, MonthView, Problem, SortedBy, Sorting};
use crate::money::sync::SOURCE as SIMPLEFIN;
use crate::money::worth::{self, WorthView};
use crate::money::Trouble;

#[derive(Serialize)]
pub(super) struct MoneyResponse {
    #[serde(flatten)]
    view: MonthView,
    /// What is wrong with where the figures come from, if anything: a bank
    /// to sign in to again, an import that failed.
    problems: Vec<Problem>,
    /// How many of them, from the front, stop the figures from being
    /// right: a failed import, a bank to sign in to again. The rest is
    /// what the bridge had to say in passing, which Money shows and Home
    /// does not.
    #[serde(skip)]
    pressing: usize,
    source: SourceStatus,
}

/// The little of it Home shows.
#[derive(Serialize)]
pub(super) struct Glance {
    month: Month,
    currency: String,
    spent_minor: i64,
    to_sort: u32,
    /// The first thing wrong that stops the figures from being right.
    problem: Option<String>,
    #[serde(serialize_with = "seconds::optional")]
    last_success_at: Option<DateTime<Utc>>,
}

async fn source_status(state: &AppState) -> Result<SourceStatus, ApiError> {
    let sync = db::source_sync(&state.pool, SIMPLEFIN).await?;
    let source_state = if !state.money.is_configured() {
        SourceState::NotConfigured
    } else if sync.last_error.is_some() {
        SourceState::Failing
    } else if sync.last_success_at.is_some() {
        SourceState::Ok
    } else {
        SourceState::NeverSynced
    };
    Ok(SourceStatus {
        state: source_state,
        last_success_at: sync.last_success_at,
        last_attempt_at: sync.last_attempt_at,
        message: sync.last_error,
    })
}

/// The currency totals are in: the one set, or the one most accounts are in.
pub(super) fn home_currency(state: &AppState, accounts: &[ledger::Account]) -> String {
    if let Some(currency) = &state.money_currency {
        return currency.clone();
    }
    let mut counts = std::collections::BTreeMap::<&str, usize>::new();
    for account in accounts {
        *counts.entry(account.currency.as_str()).or_default() += 1;
    }
    // The most common; of two as common, the first by name, so it is the same every time.
    counts
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(a.0)))
        .map_or_else(|| "USD".to_string(), |(currency, _)| currency.to_string())
}

async fn month_now(state: &AppState, month: Option<Month>) -> Result<MoneyResponse, ApiError> {
    let now = (state.now)();
    let today = now.with_timezone(&state.timezone).date_naive();
    let month = month.unwrap_or_else(|| Month::containing(today));
    let accounts = db::money_accounts(&state.pool).await?;
    let entries = db::money_entries_between(&state.pool, month.previous().first_day(), month.last_day()).await?;
    let history = db::money_history(&state.pool, month.first_day(), month.last_day()).await?;
    let currency = home_currency(state, &accounts);
    let view = ledger::month(ledger::MonthInput {
        month,
        today,
        now,
        currency: &currency,
        entries: &entries,
        accounts: &accounts,
        history,
    });

    let Trust { problems, pressing, source } = trust(state).await?;
    Ok(MoneyResponse { view, problems, pressing, source })
}

/// How far the figures can be trusted: where they come from, and what is
/// wrong with that.
struct Trust {
    problems: Vec<Problem>,
    /// How many of them, from the front, stop the figures from being right.
    pressing: usize,
    source: SourceStatus,
}

async fn trust(state: &AppState) -> Result<Trust, ApiError> {
    let source = source_status(state).await?;
    // Ordered by how much they call for: what stops the figures first.
    let mut problems = Vec::new();
    if let Some(message) = &source.message {
        problems.push(Problem { text: format!("The last import failed: {message}."), reconnect: false });
    }
    for broken in db::broken_money_connections(&state.pool).await? {
        problems.push(Problem {
            text: format!("{}: {}", broken.name, broken.problem),
            reconnect: Trouble::needs_reconnecting(&broken.code),
        });
    }
    let pressing = problems.len();
    problems.extend(db::money_notes(&state.pool).await?.into_iter().map(|text| Problem { text, reconnect: false }));
    Ok(Trust { problems, pressing, source })
}

/// What Home shows of money, or nothing while no bank has ever been
/// imported and none is set up.
pub(super) async fn glance(state: &AppState) -> Result<Option<Glance>, ApiError> {
    if !state.money.is_configured() && !db::has_money(&state.pool).await? {
        return Ok(None);
    }
    let money = month_now(state, None).await?;
    Ok(Some(Glance {
        month: money.view.month,
        currency: money.view.currency,
        spent_minor: money.view.spent_minor,
        to_sort: money.view.to_sort,
        problem: money.problems[..money.pressing].first().map(|problem| problem.text.clone()),
        last_success_at: money.source.last_success_at,
    }))
}

fn parse_month(text: Option<&str>) -> Result<Option<Month>, ApiError> {
    text.map(|text| Month::parse(text).ok_or(ApiError::BadRequest("month must look like 2026-11"))).transpose()
}

#[derive(Deserialize)]
pub(super) struct MonthQuery {
    month: Option<String>,
}

pub(super) async fn month(
    State(state): State<AppState>,
    _device: Device,
    Query(query): Query<MonthQuery>,
) -> Result<Json<MoneyResponse>, ApiError> {
    Ok(Json(month_now(&state, parse_month(query.month.as_deref())?).await?))
}

#[derive(Deserialize)]
pub(super) struct SortRequest {
    /// A category by its name, or `income`, `transfer` or `unsorted`.
    to: String,
    /// True to say it of this one entry only. Otherwise it is said of the
    /// payee, and holds for every entry of theirs the owner has not
    /// sorted by itself.
    #[serde(default)]
    only_this: bool,
    /// The month to answer with; the current one when missing.
    month: Option<String>,
}

/// The owner says what an entry is.
pub(super) async fn sort(
    State(state): State<AppState>,
    _device: Device,
    Path(id): Path<Uuid>,
    Json(request): Json<SortRequest>,
) -> Result<Json<MoneyResponse>, ApiError> {
    let month = parse_month(request.month.as_deref())?;
    let choice = Choice::parse(&request.to)
        .ok_or(ApiError::BadRequest("to must be a category, income, transfer or unsorted"))?;
    let mut tx = state.pool.begin().await?;
    let entry = db::money_entry(&mut tx, id).await?.ok_or(ApiError::NotFound)?;
    // An entry with nothing to tell its payee by can only be sorted by itself.
    let only_this = request.only_this || entry.payee_key.is_empty();
    match choice {
        Choice::Unsorted => {
            db::unsort_money_entry(&mut tx, id).await?;
            if !only_this {
                db::set_money_rule(&mut tx, &entry.payee_key, None).await?;
            }
        }
        Choice::Rule(rule) => {
            let sorting = Sorting::from_rule(&rule, entry.amount_minor, SortedBy::Owner)
                .ok_or(ApiError::BadRequest("money going out is not income"))?;
            if only_this {
                db::sort_money_entry(&mut tx, id, &sorting).await?;
            } else {
                db::set_money_rule(&mut tx, &entry.payee_key, Some(&rule)).await?;
                // This entry follows its payee from now on.
                db::unsort_money_entry(&mut tx, id).await?;
            }
        }
    }
    db::resort_money(&mut tx).await?;
    tx.commit().await?;
    Ok(Json(month_now(&state, month).await?))
}

#[derive(Deserialize)]
pub(super) struct AccountRequest {
    /// True for savings and investments: the balance stays on show and
    /// nothing in the account counts as spending.
    set_aside: bool,
    month: Option<String>,
}

pub(super) async fn set_account(
    State(state): State<AppState>,
    _device: Device,
    Path(id): Path<Uuid>,
    Json(request): Json<AccountRequest>,
) -> Result<Json<MoneyResponse>, ApiError> {
    let month = parse_month(request.month.as_deref())?;
    let mut tx = state.pool.begin().await?;
    if !db::set_money_account_aside(&mut tx, id, request.set_aside).await? {
        return Err(ApiError::NotFound);
    }
    db::resort_money(&mut tx).await?;
    tx.commit().await?;
    Ok(Json(month_now(&state, month).await?))
}

#[derive(Deserialize)]
pub(super) struct CurrencyRequest {
    /// The three letters the account is in, whatever the bank says, or
    /// null to take the bank's word again.
    currency: Option<String>,
    month: Option<String>,
}

/// The owner says what currency an account is in, where the bank has it
/// wrong. Nothing is converted: this only says which totals it is in.
pub(super) async fn set_account_currency(
    State(state): State<AppState>,
    _device: Device,
    Path(id): Path<Uuid>,
    Json(request): Json<CurrencyRequest>,
) -> Result<Json<MoneyResponse>, ApiError> {
    let month = parse_month(request.month.as_deref())?;
    let currency = match request.currency.as_deref().map(str::trim) {
        None => None,
        Some(code) if code.len() == 3 && code.chars().all(|c| c.is_ascii_uppercase()) => Some(code),
        Some(_) => return Err(ApiError::BadRequest("currency must be three capital letters, like CAD")),
    };
    let mut tx = state.pool.begin().await?;
    if !db::set_money_account_currency(&mut tx, id, currency).await? {
        return Err(ApiError::NotFound);
    }
    // Money moved is matched only within one currency.
    db::resort_money(&mut tx).await?;
    tx.commit().await?;
    Ok(Json(month_now(&state, month).await?))
}

// --- Worth ---------------------------------------------------------------

#[derive(Serialize)]
pub(super) struct WorthResponse {
    #[serde(flatten)]
    view: WorthView,
    problems: Vec<Problem>,
    source: SourceStatus,
}

/// What everything comes to, the line it has drawn since lyfe began
/// keeping it, and what the investments are in.
pub(super) async fn worth(State(state): State<AppState>, _device: Device) -> Result<Json<WorthResponse>, ApiError> {
    let now = (state.now)();
    let accounts = db::money_accounts(&state.pool).await?;
    let holdings = db::money_holdings(&state.pool).await?;
    let balances = db::money_balances(&state.pool).await?;
    let currency = home_currency(&state, &accounts);
    let view = worth::worth(worth::WorthInput {
        today: now.with_timezone(&state.timezone).date_naive(),
        now,
        currency: &currency,
        accounts: &accounts,
        holdings: &holdings,
        balances: &balances,
    });
    let Trust { problems, source, .. } = trust(&state).await?;
    Ok(Json(WorthResponse { view, problems, source }))
}

// --- The way to financial independence -----------------------------------

#[derive(Serialize)]
pub(super) struct FireResponse {
    #[serde(flatten)]
    view: FireView,
    /// What stops the figures from being right: a failed import, a bank
    /// to sign in to again. A month a bank was missing from reads low.
    problems: Vec<Problem>,
    source: SourceStatus,
}

async fn fire_now(state: &AppState) -> Result<FireResponse, ApiError> {
    let now = (state.now)();
    let today = now.with_timezone(&state.timezone).date_naive();
    let accounts = db::money_accounts(&state.pool).await?;
    let currency = home_currency(state, &accounts);
    // The months the averages can be from, and the one running.
    let mut from = Month::containing(today);
    for _ in 0..fire::MONTHS_COUNTED {
        from = from.previous();
    }
    let entries = db::money_entries_between(&state.pool, from.first_day(), today).await?;
    let counted = |account: &&ledger::Account| account.currency == currency;
    let set_aside = || accounts.iter().filter(counted).filter(|account| account.set_aside);
    let view = fire::fire(fire::FireInput {
        today,
        currency: &currency,
        flows: &ledger::flows(&entries, &currency),
        first: db::money_first_day(&state.pool).await?,
        set_aside_minor: set_aside().map(|account| account.balance_minor).sum(),
        set_aside_in_bank_minor: set_aside().filter(|account| !account.invested).map(|account| account.balance_minor).sum(),
        // What is in the bank less what is owed: nothing invested.
        on_hand_minor: accounts.iter().filter(counted).filter(|account| !account.invested).map(|account| account.balance_minor).sum(),
        plan: db::money_plan(&state.pool).await?,
    });
    let Trust { mut problems, pressing, source } = trust(state).await?;
    problems.truncate(pressing);
    Ok(FireResponse { view, problems, source })
}

pub(super) async fn fire(State(state): State<AppState>, _device: Device) -> Result<Json<FireResponse>, ApiError> {
    Ok(Json(fire_now(&state).await?))
}

#[derive(Deserialize)]
pub(super) struct PlanRequest {
    /// Hundredths of a percent: 350 is 3.5%.
    withdrawal_bp: u32,
    return_bp: u32,
    /// Missing or null to take it back.
    birth_year: Option<i32>,
    coast_age: u32,
    /// Missing leaves it as it was, for an app that does not know of it.
    emergency_fund_minor: Option<i64>,
}

/// The owner says what to assume. Answers with everything worked out again.
pub(super) async fn set_plan(
    State(state): State<AppState>,
    _device: Device,
    Json(request): Json<PlanRequest>,
) -> Result<Json<FireResponse>, ApiError> {
    let emergency_fund_minor = match request.emergency_fund_minor {
        Some(minor) => minor,
        None => db::money_plan(&state.pool).await?.emergency_fund_minor,
    };
    let plan = Plan {
        withdrawal_bp: request.withdrawal_bp,
        return_bp: request.return_bp,
        birth_year: request.birth_year,
        coast_age: request.coast_age,
        emergency_fund_minor,
    };
    let today = (state.now)().with_timezone(&state.timezone).date_naive();
    if let Some(problem) = plan.problem(today) {
        return Err(ApiError::BadRequest(problem));
    }
    db::set_money_plan(&state.pool, &plan).await?;
    Ok(Json(fire_now(&state).await?))
}
