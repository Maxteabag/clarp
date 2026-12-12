//! Single-instance rendezvous in the user's local profile. An exclusive
//! writer owns the file until exit. The pipe name can be enumerated, so
//! require a separate random capability before accepting arguments.
use super::{MAX_MESSAGE_BYTES, REPLY_TIMEOUT, decode, encode};
use std::{
    fs,
    io::{self, Write},
    os::windows::fs::OpenOptionsExt,
    path::Path,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions},
    runtime::{Builder, Runtime},
    time::timeout,
};
use uuid::Uuid;

fn runtime() -> io::Result<Runtime> {
    Builder::new_current_thread().enable_all().build()
}

fn name(id: Uuid) -> String {
    format!(r"\\.\pipe\PodDesktop-{id}")
}

pub fn forward(path: &Path, arguments: &[String]) -> bool {
    let Ok(rt) = runtime() else { return false };
    let msg = encode(arguments);
    if msg.len() > MAX_MESSAGE_BYTES + 4 {
        return false;
    }
    rt.block_on(async {
        let send = async {
            let bytes = fs::read(path).ok()?;
            let id = Uuid::from_slice(bytes.get(..16)?).ok()?;
            let secret = Uuid::from_slice(bytes.get(16..32)?).ok()?;
            let proof = Uuid::from_slice(bytes.get(32..)?).ok()?;
            let mut pipe = loop {
                match ClientOptions::new().open(name(id)) {
                    Ok(pipe) => break pipe,
                    Err(e) if e.raw_os_error() == Some(231) => {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await
                    }
                    Err(_) => return None,
                }
            };
            pipe.write_all(secret.as_bytes()).await.ok()?;
            let mut ready = [0; 16];
            pipe.read_exact(&mut ready).await.ok()?;
            if ready != *proof.as_bytes() {
                return None;
            }
            pipe.write_all(&msg).await.ok()?;
            let mut ack = [0; 2];
            pipe.read_exact(&mut ack).await.ok()?;
            (ack == *b"ok").then_some(())
        };
        matches!(timeout(REPLY_TIMEOUT, send).await, Ok(Some(())))
    })
}

async fn receive(pipe: &mut NamedPipeServer, proof: Uuid, secret: Uuid) -> Option<Vec<String>> {
    let mut key = [0; 16];
    pipe.read_exact(&mut key).await.ok()?;
    if key != *secret.as_bytes() {
        return None;
    }
    pipe.write_all(proof.as_bytes()).await.ok()?;
    let len = pipe.read_u32().await.ok()?;
    if len as usize > MAX_MESSAGE_BYTES {
        return None;
    }
    let mut data = len.to_be_bytes().to_vec();
    data.resize(4 + len as usize, 0);
    pipe.read_exact(&mut data[4..]).await.ok()?;
    let args = decode(&data).ok()??;
    pipe.write_all(b"ok").await.ok()?;
    Some(args)
}

pub fn listen(path: &Path, requested: impl Fn(Vec<String>) + Send + 'static) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let rt = runtime()?;
    let id = Uuid::new_v4();
    let secret = Uuid::new_v4();
    let proof = Uuid::new_v4();
    let mut options = ServerOptions::new();
    options.reject_remote_clients(true);
    let mut server = {
        let _guard = rt.enter();
        options.first_pipe_instance(true).create(name(id))?
    };
    options.first_pipe_instance(false);
    // FILE_SHARE_READ allows launchers to discover us, but a competing
    // listener cannot overwrite a live address. A crash releases ownership.
    let mut owner = fs::File::options()
        .create(true)
        .write(true)
        .truncate(true)
        .share_mode(1)
        .open(path)?;
    owner.write_all(
        &[
            id.as_bytes().as_slice(),
            secret.as_bytes(),
            proof.as_bytes(),
        ]
        .concat(),
    )?;
    std::thread::Builder::new()
        .name("instance-server".into())
        .spawn(move || {
            let _owner = owner;
            rt.block_on(async {
                while server.connect().await.is_ok() {
                    let Ok(next) = options.create(name(id)) else {
                        break;
                    };
                    let mut client = std::mem::replace(&mut server, next);
                    if let Ok(Some(args)) =
                        timeout(REPLY_TIMEOUT, receive(&mut client, proof, secret)).await
                    {
                        requested(args);
                    }
                }
            })
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_address_replaced_and_live_owner_receives_each_launch() {
        let path = std::env::temp_dir().join(format!("pod-{}.sock", Uuid::new_v4()));
        fs::write(&path, b"stale").unwrap();
        assert!(!forward(&path, &[]));
        let (tx, rx) = std::sync::mpsc::channel();
        listen(&path, move |args| tx.send(args).unwrap()).unwrap();
        assert!(listen(&path, |_| {}).is_err());
        for arg in ["pod://org-join?code=a%2Bb&org_id=test", "C:\\Users\\Måne A"] {
            assert!(forward(&path, &[arg.into()]));
            assert_eq!(rx.recv_timeout(REPLY_TIMEOUT).unwrap(), [arg]);
        }
        assert!(!forward(&path, &["a".repeat(MAX_MESSAGE_BYTES)]));
    }
}
