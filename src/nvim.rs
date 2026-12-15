use anyhow::{Context, Result, anyhow};
use rmpv::{Value, decode, encode};
use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::{Arc, Mutex, atomic::{AtomicU64, Ordering}};
use tokio::sync::{mpsc, oneshot};

pub enum Event {
    Notification(String, Vec<Value>),
    Disconnected,
}

#[derive(Default)]
struct Pending {
    requests: HashMap<u64, oneshot::Sender<Result<Value>>>,
    closed: bool,
}

#[derive(Clone)]
pub struct Nvim {
    output: Arc<Mutex<io::Stdout>>,
    pending: Arc<Mutex<Pending>>,
    next_id: Arc<AtomicU64>,
}

impl Nvim {
    pub fn connect(events: mpsc::UnboundedSender<Event>) -> Self {
        let nvim = Self {
            output: Arc::new(Mutex::new(io::stdout())),
            pending: Arc::new(Mutex::new(Pending::default())),
            next_id: Arc::new(AtomicU64::new(0)),
        };
        let reader = nvim.clone();
        std::thread::spawn(move || {
            let stdin = io::stdin();
            let mut input = stdin.lock();
            while let Ok(message) = decode::read_value(&mut input) {
                let Value::Array(parts) = message else { continue };
                let mut parts = parts.into_iter();
                match parts.next().and_then(|kind| kind.as_i64()) {
                    Some(1) if parts.len() == 3 => {
                        let (Some(id), Some(error), Some(result)) = (parts.next(), parts.next(), parts.next()) else { continue };
                        if let Some(reply) = id.as_u64().and_then(|id| reader.pending.lock().ok()?.requests.remove(&id)) {
                            let answer = if error == Value::Nil {
                                Ok(result)
                            } else {
                                Err(anyhow!("Neovim RPC error: {error:?}"))
                            };
                            if reply.send(answer).is_err() {
                                eprintln!("Neovim RPC response ignored: caller dropped request");
                            }
                        }
                    }
                    Some(2) if parts.len() == 2 => {
                        let (Some(method), Some(Value::Array(args))) = (parts.next(), parts.next()) else { continue };
                        if let Some(name) = method.as_str()
                            && events.send(Event::Notification(name.to_owned(), args)).is_err() {
                            break;
                        }
                    }
                    Some(0) => {
                        let Some(id) = parts.next() else { continue };
                        if reader.write(&Value::Array(vec![
                            Value::from(1), id, Value::from("unsupported request"), Value::Nil,
                        ])).is_err() {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if let Ok(mut pending) = reader.pending.lock() {
                pending.closed = true;
                pending.requests.clear();
            }
            if events.send(Event::Disconnected).is_err() {
                eprintln!("Neovim RPC host already shut down");
            }
        });
        nvim
    }

    fn write(&self, message: &Value) -> Result<()> {
        let mut output = self.output.lock().map_err(|_| anyhow!("Neovim output lock poisoned"))?;
        encode::write_value(&mut *output, message).context("write Neovim RPC MessagePack frame")?;
        output.flush().context("flush Neovim RPC MessagePack frame")?;
        Ok(())
    }

    pub async fn call(&self, method: &str, args: Vec<Value>) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.pending.lock().map_err(|_| anyhow!("Neovim request lock poisoned"))?;
            if pending.closed { return Err(anyhow!("Neovim connection closed")) }
            pending.requests.insert(id, tx);
        }
        if let Err(error) = self.write(&Value::Array(vec![
            Value::from(0), Value::from(id), Value::from(method), Value::Array(args),
        ])) {
            self.pending.lock().map_err(|_| anyhow!("Neovim request lock poisoned"))?.requests.remove(&id);
            return Err(error);
        }
        rx.await.map_err(|_| anyhow!("Neovim connection closed"))?
    }

    pub async fn command(&self, command: &str) -> Result<()> {
        self.call("nvim_command", vec![Value::from(command)]).await?;
        Ok(())
    }

    pub async fn function(&self, name: &str, args: Vec<Value>) -> Result<Value> {
        self.call("nvim_call_function", vec![Value::from(name), Value::Array(args)]).await
    }
}
