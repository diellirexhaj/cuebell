//! Ports. Reads the system's own list, so the program behind the port never sees a connection.

use std::time::Duration;

use tokio::sync::mpsc::Sender;

use crate::{cue::PortState, event::Event};

const TICK: Duration = Duration::from_millis(150);

pub async fn state(port: u16, wanted: PortState, tx: Sender<Event>) {
    let mut ticks = tokio::time::interval(TICK);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut before = None;
    loop {
        ticks.tick().await;
        let owner = listener(port).await;
        let now = if owner.is_some() { PortState::Open } else { PortState::Closed };
        if now == wanted && before != Some(now) {
            let event = match owner {
                Some(0) => Event::new("port.open", true, format!("port {port} is open")),
                Some(pid) => {
                    Event::new("port.open", true, format!("port {port} is open, process {pid} listens"))
                        .with("pid", pid)
                }
                None => Event::new("port.closed", true, format!("nobody listens on port {port}")),
            };
            if tx.send(event.already(before.is_none()).with("port", port)).await.is_err() {
                return;
            }
        }
        before = Some(now);
    }
}

/// The process that listens on a local TCP port. 0 when somebody does, but the system does not say who.
#[cfg(windows)]
pub async fn listener(port: u16) -> Option<u32> {
    use windows_sys::Win32::{
        NetworkManagement::IpHelper::{
            GetExtendedTcpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
        },
        Networking::WinSock::{AF_INET, AF_INET6},
    };

    fn table(family: u32) -> Vec<u32> {
        let mut size = 16 * 1024;
        for _ in 0..5 {
            let mut buffer = vec![0_u32; (size as usize).div_ceil(4)];
            let mut bytes = (buffer.len() * 4) as u32;
            // SAFETY: the buffer is as long as `bytes` says and aligned for the table's 32-bit fields.
            let error = unsafe {
                GetExtendedTcpTable(
                    buffer.as_mut_ptr().cast(),
                    &mut bytes,
                    0,
                    family,
                    TCP_TABLE_OWNER_PID_LISTENER,
                    0,
                )
            };
            if error == 0 {
                return buffer;
            }
            size = bytes + 4096;
        }
        Vec::new()
    }

    /// Finds the port in a table: a count, then rows of 32-bit fields.
    fn find(table: &[u32], row: usize, port_at: usize, pid_at: usize, port: u16) -> Option<u32> {
        let count = *table.first()? as usize;
        table[1..]
            .chunks_exact(row)
            .take(count)
            .find(|r| u16::from_be(r[port_at] as u16) == port)
            .map(|r| r[pid_at])
    }

    let v4 = size_of::<MIB_TCPROW_OWNER_PID>() / 4;
    let v6 = size_of::<MIB_TCP6ROW_OWNER_PID>() / 4;
    find(&table(AF_INET.into()), v4, 2, 5, port).or_else(|| find(&table(AF_INET6.into()), v6, 5, 13, port))
}

#[cfg(target_os = "linux")]
pub async fn listener(port: u16) -> Option<u32> {
    let wanted = format!(":{port:04X}");
    ["/proc/net/tcp", "/proc/net/tcp6"].iter().find_map(|path| {
        let table = std::fs::read_to_string(path).ok()?;
        table
            .lines()
            .skip(1)
            .any(|line| {
                let mut fields = line.split_whitespace().skip(1);
                fields.next().is_some_and(|local| local.ends_with(&wanted)) && fields.nth(1) == Some("0A")
            })
            .then_some(0)
    })
}

#[cfg(not(any(windows, target_os = "linux")))]
pub async fn listener(port: u16) -> Option<u32> {
    for host in ["127.0.0.1", "::1"] {
        let connect = tokio::net::TcpStream::connect((host, port));
        if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_millis(200), connect).await {
            return Some(0);
        }
    }
    None
}
