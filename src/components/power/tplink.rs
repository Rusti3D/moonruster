// The tplink_smartplug type

use super::*;

impl PowerDevice {
    pub(super) fn tplink_encrypt(data: &[u8]) -> Vec<u8> {
        let mut key: u8 = 0xAB;
        let mut res = (data.len() as u32).to_be_bytes().to_vec();
        for c in data {
            let v = key ^ c;
            key = v;
            res.push(v);
        }
        res
    }

    pub(super) fn tplink_decrypt(data: &[u8]) -> String {
        let mut key: u8 = 0xAB;
        let mut res = String::new();
        for c in data {
            res.push((key ^ c) as char);
            key = *c;
        }
        res
    }

    pub(super) fn tplink_command<'a>(&'a self, command: &'a str) -> futures::future::LocalBoxFuture<'a, Result<Value, ServerError>> {
        Box::pin(async move {
            // A stalled socket must not hold request_lock indefinitely. Bound the
            // entire command, including any child-outlet lookup, not each read.
            match tokio::time::timeout(Duration::from_secs(5), self.tplink_command_inner(command)).await {
                Ok(result) => result,
                Err(_) => {
                    let msg = format!("Error sending tplink command: {}", command);
                    log::error!("{}\nTPLink request timed out after 5 seconds", msg);
                    Err(err(msg))
                }
            }
        })
    }

    fn tplink_command_inner<'a>(&'a self, command: &'a str) -> futures::future::LocalBoxFuture<'a, Result<Value, ServerError>> {
        Box::pin(async move {
            let (timer, addr, output_id, port) = match &self.kind {
                Kind::TpLink { timer, addr, output_id, port } => (timer.clone(), addr.clone(), *output_id, *port),
                _ => return Err(err("not tplink")),
            };
            let out_cmd = match command {
                "on" | "off" => {
                    let mut c = json!({"system": {"set_relay_state": {"state": (command == "on") as i64}}});
                    if let Some(oid) = output_id {
                        let sysinfo = self.tplink_command("info").await?;
                        let child_id = sysinfo["system"]["get_sysinfo"]["children"]
                            .get(oid as usize)
                            .and_then(|c| c.get("id"))
                            .map(crate::pyfmt::py_str)
                            .ok_or_else(|| err("IndexError: list index out of range"))?;
                        c["context"] = json!({"child_ids": [child_id]});
                    }
                    c
                }
                "info" => json!({"system": {"get_sysinfo": {}}}),
                "clear_rules" => json!({"count_down": {"delete_all_rules": null}}),
                "count_off" => {
                    let delay: i64 = timer.trim().parse().map_err(|_| err(format!("invalid literal for int() with base 10: '{}'", timer)))?;
                    json!({"count_down": {"add_rule": {"enable": 1, "delay": delay, "act": 0, "name": "turn off"}}})
                }
                _ => return Err(err(format!("Invalid tplink command: {}", command))),
            };
            let res: Result<Vec<u8>, String> = async {
                let mut stream = tokio::net::TcpStream::connect(format!("{}:{}", addr, port)).await.map_err(|e| e.to_string())?;
                stream.write_all(&Self::tplink_encrypt(out_cmd.to_string().as_bytes())).await.map_err(|e| e.to_string())?;
                let mut buf = vec![0u8; 2048];
                let n = stream.read(&mut buf).await.map_err(|e| e.to_string())?;
                if n < 4 {
                    return Err("unpack requires a buffer of 4 bytes".into());
                }
                let length = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
                let mut data = buf[4..n].to_vec();
                let mut retries = 5;
                let mut remaining = length.saturating_sub(data.len());
                while remaining > 0 && retries > 0 {
                    let mut b = vec![0u8; remaining];
                    let n = stream.read(&mut b).await.map_err(|e| e.to_string())?;
                    data.extend_from_slice(&b[..n]);
                    remaining = length.saturating_sub(data.len());
                    retries -= 1;
                }
                if retries == 0 {
                    return Err("Unable to read tplink packet".into());
                }
                Ok(data)
            }
            .await;
            let data = match res {
                Ok(d) => d,
                Err(e) => {
                    let msg = format!("Error sending tplink command: {}", command);
                    log::error!("{}\n{}", msg, e);
                    return Err(err(msg));
                }
            };
            serde_json::from_str(&Self::tplink_decrypt(&data)).map_err(|e| ServerError::new(e.to_string(), 500))
        })
    }

    pub(super) async fn tplink_info(&self) -> Result<i64, ServerError> {
        let res = self.tplink_command("info").await?;
        let output_id = match &self.kind {
            Kind::TpLink { output_id, .. } => *output_id,
            _ => None,
        };
        let v = match output_id {
            Some(oid) => res["system"]["get_sysinfo"]["children"].get(oid as usize).and_then(|c| c.get("state")).cloned(),
            None => res["system"]["get_sysinfo"].get("relay_state").cloned(),
        };
        v.and_then(|v| v.as_i64()).ok_or_else(|| err("KeyError"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::{TcpListener, TcpStream};

    fn device(port: u16) -> Rc<PowerDevice> {
        Rc::new(PowerDevice {
            name: "test".into(),
            type_: "tplink_smartplug".into(),
            state: RefCell::new("off".into()),
            request_lock: tokio::sync::Mutex::new(()),
            init_task: Default::default(),
            locked_while_printing: false,
            off_when_shutdown: false,
            off_when_shutdown_delay: 0.0,
            shutdown_timer: Default::default(),
            restart_delay: 1.0,
            klipper_restart: false,
            bound_services: RefCell::new(Vec::new()),
            need_scheduled_restart: Cell::new(false),
            on_when_queued: false,
            initial_state: Cell::new(None),
            restrict_actions: true,
            poll_task: Default::default(),
            poll_interval: Cell::new(None),
            last_update_time: Cell::new(0.0),
            timer_handle: Default::default(),
            kind: Kind::TpLink {
                timer: String::new(),
                addr: "127.0.0.1".into(),
                output_id: None,
                port: port.into(),
            },
        })
    }

    async fn read_request(stream: &mut TcpStream) {
        let length = stream.read_u32().await.unwrap();
        let mut request = vec![0; length as usize];
        stream.read_exact(&mut request).await.unwrap();
    }

    // Exercise both an unanswered request and a reply that stalls partway
    // through its payload. A later request must work without a server restart.
    async fn stalled_reply_recovers(partial: bool) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dev = device(listener.local_addr().unwrap().port());
        let peer = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_request(&mut stream).await;
            if partial {
                stream.write_all(&[0, 0, 0, 10, 1]).await.unwrap();
            }
            // The command deadline should cancel the read and close its socket.
            let mut byte = [0];
            assert_eq!(stream.read(&mut byte).await.unwrap(), 0);
            let (mut stream, _) = listener.accept().await.unwrap();
            read_request(&mut stream).await;
            let response = json!({"system": {"get_sysinfo": {"relay_state": 0}}});
            stream.write_all(&PowerDevice::tplink_encrypt(response.to_string().as_bytes())).await.unwrap();
        });

        let first = async {
            // Same lock lifetime as process_request: errors must unwind it.
            let _guard = dev.request_lock.lock().await;
            dev.tplink_info().await
        };
        let error = tokio::time::timeout(Duration::from_secs(8), first).await
            .expect("TPLink request remained stuck").unwrap_err();
        assert_eq!(error.message, "Error sending tplink command: info");
        assert!(dev.request_lock.try_lock().is_ok());
        let next = async {
            let _guard = dev.request_lock.lock().await;
            dev.tplink_info().await
        };
        assert_eq!(tokio::time::timeout(Duration::from_secs(3), next).await.unwrap().unwrap(), 0);
        peer.await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unanswered_request_times_out_and_recovers() {
        stalled_reply_recovers(false).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn partial_reply_times_out_and_recovers() {
        stalled_reply_recovers(true).await;
    }
}
