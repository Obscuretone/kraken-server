use kraken::desktop_bridge::{Operation, Reply, call};
use kraken::engine::INPUT_LIMIT;
use kraken::schedules::management::{self, Denial};
use serde_json::{Value, json};
use std::io::{self, BufRead, Read, Write};
use std::path::Path;

const TOOL: &str = "schedule_wakeup";
const MONITOR_TOOL: &str = "schedule_monitor_wakeup";
const FRAME_LIMIT: u64 = (INPUT_LIMIT * 6 + 16 * 1024) as u64;

pub(crate) fn run(socket: &Path, capability: &str) -> io::Result<()> {
    if !socket.is_absolute() || !kraken::claude_store::is_uuid(capability) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid wakeup tool connection.",
        ));
    }
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        if (&mut input)
            .take(FRAME_LIMIT + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(());
        }
        if line.len() as u64 > FRAME_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Wakeup tool frame is too large.",
            ));
        }
        let response = match serde_json::from_slice::<Value>(&line) {
            Ok(request) => {
                let Some(id) = request.get("id") else {
                    continue;
                };
                let result = if request["jsonrpc"] == "2.0" && (id.is_string() || id.is_number()) {
                    respond(socket, capability, &request)
                } else {
                    Err((-32600, "Invalid request"))
                };
                match result {
                    Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
                    Err((code, message)) => error(id, code, message),
                }
            }
            Err(_) => error(&Value::Null, -32700, "Invalid JSON"),
        };
        serde_json::to_writer(&mut output, &response)?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
}

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn respond(socket: &Path, capability: &str, request: &Value) -> Result<Value, (i32, &'static str)> {
    let result = match request["method"].as_str() {
        Some("initialize") => {
            let version = match request["params"]["protocolVersion"].as_str() {
                Some(version @ ("2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25")) => {
                    version
                }
                _ => "2025-11-25",
            };
            json!({"protocolVersion":version,"capabilities":{"tools":{}},"serverInfo":{"name":"Kraken wakeup","version":env!("CARGO_PKG_VERSION")}})
        }
        Some("ping") => json!({}),
        Some("tools/list") => json!({"tools":[{
            "name":TOOL,
            "description":"Set one wakeup on the Kraken host. After this turn ends, Kraken will resume this same chat with the supplied prompt when the timer is due. Use it when the user asks you to check back later.",
            "inputSchema":{"type":"object","additionalProperties":false,
                "properties":{
                    "delay_seconds":{"type":"integer","minimum":1,"maximum":u32::MAX},
                    "prompt":{"type":"string","description":"Instructions for the follow-up turn"},
                    "reason":{"type":"string","description":"A short reason the user can see"}
                },
                "required":["delay_seconds","prompt","reason"]
            }
        },{
            "name":MONITOR_TOOL,
            "description":"Set one wakeup on the Kraken host for completion of a Monitor started in this turn. Kraken resumes this same chat with the supplied prompt after the turn ends and the Monitor completes. The timeout sets when Kraken stops waiting.",
            "inputSchema":{"type":"object","additionalProperties":false,
                "properties":{
                    "task_id":{"type":"string","description":"Task ID returned by Monitor","minLength":1,"maxLength":128},
                    "timeout_seconds":{"type":"integer","minimum":1,"maximum":u32::MAX},
                    "prompt":{"type":"string","description":"Instructions for the follow-up turn"},
                    "reason":{"type":"string","description":"A short reason the user can see"}
                },
                "required":["task_id","timeout_seconds","prompt","reason"]
            }
        }]}),
        Some("tools/call") => {
            let arguments = request["params"]["arguments"].clone();
            let capability = capability.to_owned();
            let operation = match request["params"]["name"].as_str() {
                Some(TOOL) => Operation::AgentWakeup {
                    capability,
                    wakeup: serde_json::from_value(arguments)
                        .map_err(|_| (-32602, "Expected delay_seconds, prompt, and reason"))?,
                },
                Some(MONITOR_TOOL) => Operation::AgentMonitorWakeup {
                    capability,
                    wakeup: serde_json::from_value(arguments)
                        .map_err(|_| (-32602, "Expected task_id, timeout_seconds, prompt, and reason"))?,
                },
                _ => return Err((-32602, "Unknown tool")),
            };
            schedule(socket, operation)
        }
        _ => return Err((-32601, "Method not found")),
    };
    Ok(result)
}

fn schedule(socket: &Path, operation: Operation) -> Value {
    let monitor = matches!(operation, Operation::AgentMonitorWakeup { .. });
    let message = match call(socket, operation) {
        Ok(Reply::Automation {
            result: management::Reply::WakeupChanged { wakeup },
        }) => {
            let status = wakeup.run.map_or("Scheduled", |run| run.phase.label());
            let mut receipt = json!({"id":wakeup.id,"reason":wakeup.spec.reason,"status":status});
            let deadline = if monitor { "expires_unix_seconds" } else { "due_unix_seconds" };
            receipt[deadline] = json!(wakeup.spec.due);
            return json!({"content":[{"type":"text","text":receipt.to_string()}]});
        }
        Ok(Reply::Automation {
            result:
                management::Reply::Denied {
                    code: Denial::WrongProvider,
                },
        }) => "This workspace does not have permission to run Claude wakeups.",
        Ok(
            Reply::Busy
            | Reply::Automation {
                result: management::Reply::Denied { code: Denial::Busy },
            },
        ) => "This chat already has a wakeup or the host is busy.",
        Ok(
            Reply::InvalidRequest
            | Reply::Automation {
                result:
                    management::Reply::Denied {
                        code: Denial::InvalidRequest,
                    },
            },
        ) => {
            if monitor {
                "Use the task ID of a Monitor started in this turn, a positive timeout, a prompt and a short reason."
            } else {
                "Use a positive delay, a prompt and a short reason."
            }
        }
        Err(_) => {
            "Kraken could not confirm the wakeup. Retry the same request to check its receipt."
        }
        _ => "Kraken could not schedule a wakeup from this turn.",
    };
    json!({"isError":true,"content":[{"type":"text","text":message}]})
}
