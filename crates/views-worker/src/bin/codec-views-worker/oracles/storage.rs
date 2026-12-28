use std::collections::BTreeMap;
use std::str;

use triergon::{Budget, Bytes, Error, WorkBudget};
use triergon_codec::{BudgetVec, Reservation};
use triergon_harness_runner::Operation;
use views_worker::{Result, Rows, no_arguments, number, view, words};

enum Allocation {
    Reservation(Reservation),
    Bytes(Bytes),
    Vector(BudgetVec<u8>),
}

fn verdict(result: triergon::Result<()>) -> Result<u64> {
    Ok(match result {
        Ok(()) => 0,
        Err(Error::Limit { .. }) => 1,
        Err(Error::Backpressure(_)) => 2,
        Err(Error::Invalid(_)) => 3,
        Err(Error::Overflow) => 4,
        Err(error) => return Err(format!("unexpected storage error: {error}").into()),
    })
}

fn step<'a>(
    pool: &Budget,
    live: &mut BTreeMap<&'a str, Allocation>,
    fields: &[&'a str],
) -> Result<u64> {
    let result = match fields {
        ["reserve", name, count] => pool
            .reserve(number(count)?)
            .map(|charge| live.insert(*name, Allocation::Reservation(charge))),
        ["bytes", name, count] => {
            let count: usize = number(count)?;
            Bytes::copy_from_slice(pool, &vec![0x5a; count])
                .map(|value| live.insert(*name, Allocation::Bytes(value)))
        }
        ["vector", name] => Ok(live.insert(*name, Allocation::Vector(BudgetVec::new(pool)))),
        ["release", name] if live.contains_key(name) => Ok(live.remove(name)),
        ["resize", name, count] => {
            let Some(Allocation::Reservation(charge)) = live.get_mut(name) else {
                return Err("resize needs a reservation".into());
            };
            charge.resize_to(number(count)?).map(|()| None)
        }
        ["grow", name, count] => {
            let Some(Allocation::Vector(vector)) = live.get_mut(name) else {
                return Err("grow needs a vector".into());
            };
            vector.try_reserve_exact(number(count)?).map(|()| None)
        }
        ["fill", name, count] => {
            let Some(Allocation::Vector(vector)) = live.get_mut(name) else {
                return Err("fill needs a vector".into());
            };
            vector
                .try_extend_from_slice(&vec![0x5a; number(count)?])
                .map(|()| None)
        }
        ["clone", name, source] => {
            let copy = match live.get(source) {
                Some(Allocation::Bytes(bytes)) => Ok(Allocation::Bytes(bytes.clone())),
                Some(Allocation::Vector(vector)) => vector.try_clone().map(Allocation::Vector),
                _ => return Err("clone needs bytes or a vector".into()),
            };
            copy.map(|copy| live.insert(*name, copy))
        }
        ["split", name, source, start, end] => {
            let Some(Allocation::Bytes(bytes)) = live.get(source) else {
                return Err("split needs bytes".into());
            };
            bytes
                .slice(number(start)?..number(end)?)
                .map(|part| live.insert(*name, Allocation::Bytes(part)))
        }
        ["freeze", name] => {
            let Some(Allocation::Vector(vector)) = live.remove(name) else {
                return Err("freeze needs a vector".into());
            };
            match vector.freeze() {
                Ok(bytes) => Ok(live.insert(*name, Allocation::Bytes(bytes))),
                Err(refused) => {
                    live.insert(*name, Allocation::Vector(refused.value));
                    Err(refused.error)
                }
            }
        }
        _ => return Err(format!("invalid storage step: {}", fields.join(" ")).into()),
    };
    verdict(result.map(drop))
}

pub(crate) fn prepare<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    no_arguments(arguments)?;
    let mut lines = str::from_utf8(input)?
        .lines()
        .map(|line| line.split_ascii_whitespace().collect::<Vec<_>>());
    let header = lines.next().ok_or("missing budget script header")?;
    let [kind, limit] = header.as_slice() else {
        return Err("invalid budget script header".into());
    };
    let limit: u64 = number(limit)?;
    let (overhead, owner) = match *kind {
        "work" => {
            let steps: Vec<_> = lines.collect();
            return view("budget", move |rows| charge_work(limit, &steps, rows));
        }
        "storage" => (Budget::control_storage_bytes(), 0),
        "owner" => {
            let owner = Bytes::owner_overhead_bytes();
            (Budget::control_storage_bytes() + owner, owner)
        }
        "bare" => (0, 0),
        _ => return Err("invalid budget script header".into()),
    };
    let limit = usize::try_from(limit)?
        .checked_add(overhead)
        .ok_or("storage budget overflow")?;
    let steps: Vec<_> = lines.collect();
    view("budget", move |rows| {
        charge_storage(limit, owner, &steps, rows)
    })
}

fn charge_work(limit: u64, steps: &[Vec<&str>], rows: &mut Rows<'_>) -> Result {
    let mut budget = WorkBudget::new(limit);
    for step in steps {
        let outcome = match step.as_slice() {
            ["charge", n] => budget.take(number(n)?),
            ["try_charge", n] => u64::from(budget.try_charge(number(n)?)),
            _ => return Err("invalid work budget step".into()),
        };
        rows.row(3, &[outcome, budget.spent(), budget.remaining()])?;
    }
    Ok(())
}

/// Run a storage script in a pool of `limit` bytes, `owner` of which are the header of
/// the one backing allocation an owner script keeps.
fn charge_storage(limit: usize, owner: usize, steps: &[Vec<&str>], rows: &mut Rows<'_>) -> Result {
    let control = Budget::control_storage_bytes();
    let budget = match Budget::new(limit) {
        Ok(budget) => budget,
        Err(error) => return rows.row(8, &[verdict(Err(error))?]),
    };
    let mut live = BTreeMap::new();
    let shared_pool = budget.clone();
    let same = budget.same_pool(&shared_pool);
    rows.row(3, &words![same, 0, limit - control - owner])?;
    for fields in steps {
        let outcome = step(&shared_pool, &mut live, fields)?;
        let has_owner = live
            .values()
            .any(|value| matches!(value, Allocation::Bytes(_)));
        // Check the owner charge while projecting the target-dependent header out of
        // the trace.
        let live_header = if has_owner { owner } else { 0 };
        let charged = budget
            .used()
            .checked_sub(control + live_header)
            .ok_or("missing control or shared-owner charge")?;
        let remaining = budget
            .available()
            .checked_sub(owner - live_header)
            .ok_or("storage charge consumed the reserved owner header")?;
        rows.row(3, &words![outcome, charged, remaining])?;
    }
    Ok(())
}
