use std::str;

use triergon_bitstream::cabac::{Engine, FullRegister, RegisterLayout, WithHeadroom, init_state};
use triergon_harness_runner::Operation;
use views_worker::{Result, Rows, number, require, view, words};

#[derive(Clone, Copy)]
enum Call {
    New(usize),
    Restart(usize),
    Init(usize, i8, i8, i32),
    State(usize, u8),
    Decision(usize, bool),
    Refill,
    Bypass,
    Bits(u32),
    Peek(u32),
    Consume(u32),
    Unary(u32),
    Terminate,
    Data,
}

fn call(line: &str, length: usize) -> Result<Call> {
    let fields: Vec<_> = line.split_ascii_whitespace().collect();
    let call = match fields.as_slice() {
        ["new", start] => Call::New(number(start)?),
        ["restart", start] => Call::Restart(number(start)?),
        ["init", slot, m, n, qp] => Call::Init(number(slot)?, number(m)?, number(n)?, number(qp)?),
        ["state", slot, state] => Call::State(number(slot)?, number(state)?),
        ["decision", slot] => Call::Decision(number(slot)?, true),
        ["unfilled", slot] => Call::Decision(number(slot)?, false),
        ["refill"] => Call::Refill,
        ["bypass"] => Call::Bypass,
        ["bits", count] => Call::Bits(number(count)?),
        ["peek", count] => Call::Peek(number(count)?),
        ["consume", count] => Call::Consume(number(count)?),
        ["unary", max] => Call::Unary(number(max)?),
        ["terminate"] => Call::Terminate,
        ["data"] => Call::Data,
        _ => return Err(format!("invalid CABAC operation: {line}").into()),
    };
    match call {
        Call::New(start) | Call::Restart(start) if start > length + 8 => {
            Err("CABAC start exceeds the scripted padding limit".into())
        }
        Call::Bits(33..) | Call::Peek(17..) | Call::Consume(17..) => {
            Err("CABAC bypass count out of range".into())
        }
        Call::Init(128.., ..) | Call::State(128.., _) | Call::Decision(128.., _) => {
            Err("CABAC context index out of range".into())
        }
        _ => Ok(call),
    }
}

pub(crate) fn prepare<'a>(input: &'a [u8], arguments: &[&str]) -> Result<Operation<'a>> {
    let mut lines = str::from_utf8(input)?.lines();
    let hex = lines.next().ok_or("missing CABAC bytes")?;
    require(
        hex.bytes().all(|byte| byte.is_ascii_hexdigit()) && hex.len().is_multiple_of(2),
        "expected a complete hexadecimal byte string",
    )?;
    let data = triergon_harness_protocol::unhex(hex);
    let calls = lines
        .map(|line| call(line, data.len()))
        .collect::<Result<Vec<_>>>()?;
    let execute = match arguments {
        ["plain"] => run::<FullRegister>,
        ["headroom"] => run::<WithHeadroom>,
        _ => return Err("expected CABAC layout plain or headroom".into()),
    };
    view("cabac-engine", move |rows| execute(&data, &calls, rows))
}

fn run<L: RegisterLayout>(data: &[u8], calls: &[Call], rows: &mut Rows<'_>) -> Result {
    let mut engine = None;
    let mut contexts = [0; 128];
    let mut last_peek = None;
    for (index, &call) in calls.iter().enumerate() {
        if !matches!(call, Call::Peek(_) | Call::Consume(_)) {
            last_peek = None;
        }
        let mut words = vec![index as u64];
        let mut bytes = &[][..];
        let mut kind = 3;
        match call {
            Call::New(start) => {
                engine = Engine::<L>::new(data, start).ok();
                if engine.is_none() {
                    kind = 8;
                }
            }
            Call::Init(slot, m, n, qp) => {
                let state = init_state(i32::from(m), i32::from(n), qp);
                contexts[slot] = state;
                words.push(u64::from(state));
            }
            Call::State(slot, state) => contexts[slot] = state,
            call => {
                let current = engine
                    .as_mut()
                    .ok_or("CABAC operation before initialization")?;
                match call {
                    Call::Restart(start) => {
                        if current.restart(start).is_err() {
                            kind = 8;
                        }
                    }
                    Call::Refill => current.refill(),
                    Call::Decision(slot, refill) => {
                        let state = &mut contexts[slot];
                        let bin = if refill {
                            current.decision(state)
                        } else {
                            current.decision_unfilled(state)
                        };
                        words.extend([u64::from(bin), u64::from(*state)]);
                    }
                    Call::Bypass => words.push(u64::from(current.bypass())),
                    Call::Bits(count) => words.push(u64::from(current.bypass_bits(count))),
                    Call::Peek(count) => {
                        let bins = current.peek_bypass(count);
                        last_peek = Some((count, bins));
                        words.push(u64::from(bins));
                    }
                    Call::Consume(count) => {
                        let (peeked, bins) = last_peek.take().ok_or("consume without peek")?;
                        require(count <= peeked, "consume exceeds peek")?;
                        current.consume_bypass(count, bins >> (peeked - count));
                    }
                    Call::Unary(max) => words.push(u64::from(current.bypass_unary(max))),
                    Call::Terminate => words.push(u64::from(current.terminate())),
                    Call::Data => {
                        bytes = current.data();
                        words.push(bytes.len() as u64);
                    }
                    Call::New(_) | Call::Init(..) | Call::State(..) => unreachable!(),
                }
            }
        }
        if let Some(current) = &engine {
            words.extend(words![
                current.bits_read(),
                current.aligned_byte_position(),
                current.next_byte()
            ]);
        }
        rows.row_with(kind, &words, bytes)?;
    }
    Ok(())
}
