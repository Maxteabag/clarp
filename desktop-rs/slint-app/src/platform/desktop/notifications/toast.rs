//! Ordered per-chat Windows notifications. The installer registers this
//! AppUserModelID for the current Windows user.
use super::Note;
use std::sync::{OnceLock, mpsc};
use windows::{
    Data::Xml::Dom::XmlDocument,
    UI::Notifications::{ToastNotification, ToastNotificationManager},
    core::{HSTRING, Result, h},
};

pub(super) fn native_popup(host: &str, session: &str, note: Option<Note>) {
    static WORKER: OnceLock<mpsc::Sender<(String, Option<Note>)>> = OnceLock::new();
    let worker = WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<(String, Option<Note>)>();
        std::thread::spawn(move || {
            for (tag, note) in rx {
                if let Err(error) = update(&tag.into(), note) {
                    eprintln!("Pod notification failed: {error}");
                }
            }
        });
        tx
    });
    let hash = clarp_core::org_client::sha256_hex(format!("{host}\0{session}").as_bytes());
    let _ = worker.send((hash[..16].to_owned(), note));
}

fn update(tag: &HSTRING, note: Option<Note>) -> Result<()> {
    let app = h!("MaxTeaBag.Pod.Desktop");
    let group = h!("messages");
    let Some(note) = note else {
        return ToastNotificationManager::History()?.RemoveGroupedTagWithId(tag, group, app);
    };
    let xml = XmlDocument::new()?;
    let audio = if note.sound {
        ""
    } else {
        r#"<audio silent="true"/>"#
    };
    xml.LoadXml(&format!(r#"<toast><visual><binding template="ToastGeneric"><text/><text/></binding></visual>{audio}</toast>"#).into())?;
    let nodes = xml.GetElementsByTagName(h!("text"))?;
    for (i, text) in [note.title, note.body].into_iter().enumerate() {
        nodes
            .Item(i as u32)?
            .AppendChild(&xml.CreateTextNode(&text.into())?)?;
    }
    let toast = ToastNotification::CreateToastNotification(&xml)?;
    toast.SetTag(tag)?;
    toast.SetGroup(group)?;
    ToastNotificationManager::CreateToastNotifierWithId(app)?.Show(&toast)
}
