//! Keep credential operations in UI order. A slow write that completes
//! after sign-out must not recreate an account on the next launch.
use std::{cell::RefCell, rc::Rc};

use clarp_core::org_client::{OrgConfig, org_credential_key};
use clarp_net::credentials::Backend;
use tokio::task::JoinHandle;

use super::{STATE, run_check_health, session, sync_config_to_bridge};
use crate::App;

thread_local! {
    static LAST: RefCell<Option<JoinHandle<()>>> = const { RefCell::new(None) };
}

pub(super) fn enabled() -> bool {
    std::env::var("CLARP_KEYRING").map_or(true, |v| v != "off")
}

fn ordered<F>(app: &Rc<App>, operation: impl FnOnce(Backend) -> F)
where
    F: Future<Output = ()> + Send + 'static,
{
    let engine = app.engine.borrow();
    let task = operation(Backend::from_settings(engine.settings()));
    LAST.with(|last| {
        let prior = last.take();
        last.replace(Some(engine.runtime().spawn(async move {
            if let Some(prior) = prior {
                let _ = prior.await;
            }
            task.await;
        })));
    });
}

pub(super) fn persist_org_secrets(app: &Rc<App>, cfg: &OrgConfig) {
    if !enabled() {
        return;
    }
    if !cfg.has_secrets() {
        return remove_org_secrets(app, &cfg.effective_base_url());
    }
    let key = org_credential_key(&cfg.effective_base_url());
    let payload = cfg.encode_secrets();
    ordered(app, move |backend| async move {
        if let Err(err) = backend.store(&key, &payload).await {
            eprintln!("clarp-slint: could not store org credentials: {err}");
        }
    });
}

pub(super) fn remove_org_secrets(app: &Rc<App>, base_url: &str) {
    if !enabled() {
        return;
    }
    let key = org_credential_key(base_url);
    ordered(app, move |backend| async move {
        if let Err(err) = backend.remove(&key).await {
            eprintln!("clarp-slint: could not remove org credentials: {err}");
        }
    });
}

pub(super) fn restore(app: &Rc<App>, base: String) {
    let key = org_credential_key(&base);
    let login = session::current();
    ordered(app, move |backend| async move {
        let raw = backend.lookup(&key).await;
        login.deliver(move |window| {
            STATE.with(|s| {
                let mut state = s.borrow_mut();
                let cfg = &mut state.config;
                if cfg.effective_base_url() == base && !cfg.has_secrets() && cfg.apply_secrets_json(&raw) {
                    sync_config_to_bridge(&window, cfg);
                }
            });
            run_check_health(&window);
        });
    });
}
