use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use clarp_shim::{Reply, Request};

use super::*;

fn serve(connection: UnixStream, me: &Arc<Connection>, control: &Arc<Control>) {
    let Ok(mut read_half) = connection.try_clone() else {
        return;
    };
    let mut write_half = connection;
    let mut taken: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8 * 1024];
    let mut ended = false;
    while !ended {
        // Waiting for the next request is done without the turn.
        if !me.pending.load(Ordering::SeqCst) {
            waits(me.socket.as_fd(), true);
        }
        // Whether a whole request waits, and how much of one is begun.
        let note = |taken: &[u8]| {
            let whole = taken
                .iter()
                .rposition(|byte| *byte == b'\n')
                .map_or(0, |at| at + 1);
            me.pending.store(whole > 0, Ordering::SeqCst);
            me.partial.store(taken.len() - whole, Ordering::SeqCst);
        };
        let turn = lock(&me.turn);
        if !me.pending.load(Ordering::SeqCst) {
            match read_half.read(&mut chunk) {
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Ok(0) if taken.is_empty() => break,
                Ok(0) => ended = true,
                Ok(read) => taken.extend_from_slice(&chunk[..read]),
                Err(_) => break,
            }
            note(&taken);
        }
        // A whole line, or what is left when the other end has finished.
        let end = match taken.iter().position(|byte| *byte == b'\n') {
            Some(at) => at,
            None if ended => taken.len(),
            None => continue,
        };
        // Counted before the line leaves `pending`, so the shim never sees it neither waiting
        // nor being answered.
        let _answering = Answering::of(&control.answering);
        let mut line: Vec<u8> = taken.drain(..end).collect();
        if !taken.is_empty() {
            taken.remove(0);
        }
        note(&taken);
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        let Ok(line) = String::from_utf8(line) else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let request = serde_json::from_str::<Request>(&line);
        let follow = matches!(request, Ok(Request::Follow));
        // A stop is answered before it is carried out. A tool that is told to end may be gone
        // at once, and the shim with it: an answer written afterwards may never leave, and
        // whoever asked would read that nobody answered (seen once in a hundred runs of the
        // shim's own test, 17 Nov 2026).
        let stop = match &request {
            Ok(Request::Stop { grace_ms }) => Some(*grace_ms),
            _ => None,
        };
        let mut after_write = None;
        let mut reply = match request {
            Ok(request) => control.handle(request, me, &mut after_write),
            Err(error) => Reply::failed(format!("not a request: {error}")),
        };
        drop(turn);
        if let Some(receipt) = after_write
            && receipt.recv() != Ok(true)
        {
            reply = Reply::failed("the tool's input is closed");
        }
        let text = serde_json::to_string(&reply).map(|text| text + "\n");
        let consumed = reply.killed == Some(true);
        let can_write = !consumed
            || write_half
                .set_write_timeout(Some(Duration::from_millis(100)))
                .is_ok();
        let written = can_write
            && text
                .as_ref()
                .is_ok_and(|text| write_half.write_all(text.as_bytes()).is_ok());
        if consumed {
            *lock(&control.stage) = StopStage::Signalled;
            control.changed.notify_all();
            break;
        }
        // Whether or not the answer could be given, what was asked is done.
        if let Some(grace_ms) = stop {
            control.stop(grace_ms, true);
        }
        if !written {
            break;
        }
        if follow {
            // From here this connection only carries hints, written by the thread that owns the
            // spool. They must never make that thread wait.
            if write_half.set_nonblocking(true).is_ok() {
                let _ = control.to_spool.send(ToSpool::Follow(write_half));
            }
            break;
        }
    }
    lock(&control.connections).retain(|other| !Arc::ptr_eq(other, me));
}

/// Takes the socket's connections, each under the list of connections: a connection is waiting
/// in the listener or is in the list, never between.
pub(crate) fn accept(listener: &UnixListener, control: &Arc<Control>) {
    loop {
        if !waits(listener.as_fd(), true) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let mut connections = lock(&control.connections);
        let Ok((connection, _)) = listener.accept() else {
            continue;
        };
        let me = match connection.as_fd().try_clone_to_owned() {
            Ok(socket) if connection.set_nonblocking(false).is_ok() => Arc::new(Connection {
                socket,
                turn: Mutex::new(()),
                pending: AtomicBool::new(false),
                partial: AtomicUsize::new(0),
            }),
            _ => continue,
        };
        connections.push(me.clone());
        drop(connections);
        let control = control.clone();
        std::thread::spawn(move || serve(connection, &me, &control));
    }
}

pub(crate) fn listen(socket: &Path) -> std::io::Result<UnixListener> {
    let _ = std::fs::remove_file(socket);
    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let listener = UnixListener::bind(socket)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(listener)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn control_socket_is_bound_with_0600_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!("clarp-shim-sock-{}", std::process::id()));
        let sock = dir.join("control.sock");
        let listener = listen(&sock).unwrap();
        let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        drop(listener);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
