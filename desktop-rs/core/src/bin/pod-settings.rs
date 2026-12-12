//! JSON filter for pod-ctl. Only the caller opens or replaces a settings file.
use clarp_core::{prefs, settings::Settings};
use serde_json::{Value, json};

fn transform(request: &Value) -> Option<Value> {
    if request["operation"] == "schema" {
        let mut schema = prefs::schema();
        schema["properties"]
            .as_object_mut()?
            .retain(|key, _| prefs::is_portable_key(key));
        schema["properties"]["clarpSettingsVersion"] = json!({"const":1});
        schema["required"] = json!(["clarpSettingsVersion"]);
        schema["additionalProperties"] = json!(false);
        return Some(schema);
    }
    let mut settings = Settings::in_memory();
    for (key, value) in request["current"].as_object()? {
        settings.set(key, value.clone());
    }
    match request["operation"].as_str()? {
        "export" => Some(prefs::export(&settings)),
        "import" if request["file"]["clarpSettingsVersion"] == 1 => {
            let (_, errors) = prefs::import(&mut settings, &request["file"]);
            errors.is_empty().then(|| json!(settings.values()))
        }
        _ => None,
    }
}

fn main() {
    let input: Value = serde_json::from_reader(std::io::stdin()).unwrap_or_default();
    let Some(output) = transform(&input) else {
        eprintln!("Invalid or nonportable desktop settings");
        std::process::exit(2);
    };
    println!("{output}");
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn secrets_do_not_round_trip() {
        let local = json!({"connection/token":"private","credentials/command":"private"});
        let portable = transform(&json!({"operation":"export","current":local})).unwrap();
        assert_eq!(portable, json!({"clarpSettingsVersion":1}));
        assert_eq!(
            transform(&json!({"operation":"import","current":local,"file":portable})),
            Some(local)
        );
        assert!(transform(&json!({"operation":"import","current":{},"file":{"clarpSettingsVersion":1,"credentials/command":"bad"}})).is_none());
        assert!(
            transform(&json!({"operation":"schema"})).unwrap()["properties"]
                .get("credentials/command")
                .is_none()
        );
    }
}
