//! Per-user Windows Data Protection. An organization session can exceed a
//! generic credential's size limit, so protect the entire blob in one call.
use std::{
    fs, io,
    path::PathBuf,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    },
};

fn crypt(bytes: &[u8], key: &[u8], protect: bool) -> io::Result<Vec<u8>> {
    let blob = |data: &[u8]| -> io::Result<_> {
        Ok(CRYPT_INTEGER_BLOB {
            cbData: data
                .len()
                .try_into()
                .map_err(|_| io::ErrorKind::InvalidInput)?,
            pbData: data.as_ptr().cast_mut(),
        })
    };
    let input = blob(bytes)?;
    let entropy = blob(key)?;
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: DPAPI reads the input and server binding only for this call.
    // It allocates the result with LocalAlloc. No machine-wide access or UI.
    unsafe {
        let ok = if protect {
            CryptProtectData(
                &input,
                null(),
                &entropy,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                &entropy,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let result = if output.cbData == 0 {
            vec![]
        } else {
            std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec()
        };
        LocalFree(output.pbData.cast());
        Ok(result)
    }
}

async fn with_key<T: Send + 'static>(
    server: &str,
    work: impl FnOnce(PathBuf, &[u8]) -> io::Result<T> + Send + 'static,
) -> Result<T, String> {
    let key = clarp_core::settings::normalized_base_url(server);
    tokio::task::spawn_blocking(move || {
        let dir = clarp_core::dirs::data_home()
            .ok_or("Windows application data unavailable")?
            .join("credentials");
        let path = dir.join(clarp_core::org_client::sha256_hex(key.as_bytes()));
        work(path, key.as_bytes()).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

pub async fn lookup(server: &str) -> String {
    with_key(server, |path, key| {
        let data = crypt(&fs::read(path)?, key, false)?;
        String::from_utf8(data).map_err(io::Error::other)
    })
    .await
    .unwrap_or_default()
}

pub async fn store(server: &str, token: &str) -> Result<(), String> {
    let token = token.to_owned();
    with_key(server, move |path, key| {
        use std::io::Write;
        let encrypted = crypt(token.as_bytes(), key, true)?;
        fs::create_dir_all(path.parent().unwrap())?;
        let tmp = path.with_extension(format!(
            "{}.{}.tmp",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let mut file = fs::File::create_new(&tmp)?;
        let result = file.write_all(&encrypted).and_then(|()| file.sync_all());
        drop(file);
        let result = result.and_then(|()| fs::rename(&tmp, path));
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result
    })
    .await
}

pub async fn remove(server: &str) -> Result<(), String> {
    with_key(server, |path, _| match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn long_sessions_are_bound_to_the_server_and_replaceable() {
        let host = format!("org-session:https://{}.invalid", uuid::Uuid::new_v4());
        let session = "private token".repeat(1024);
        store(&host, &session).await.unwrap();
        assert_eq!(lookup(&host).await, session);
        let encrypted = crypt(session.as_bytes(), b"one", true).unwrap();
        assert!(crypt(&encrypted, b"two", false).is_err());
        store(&host, "next").await.unwrap();
        assert_eq!(lookup(&host).await, "next");
        remove(&host).await.unwrap();
        assert!(lookup(&host).await.is_empty());
    }
}
