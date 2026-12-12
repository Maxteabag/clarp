//! Parse the entire SCIM change before touching the account. Some directory
//! clients still send the boolean as "False" or "True" (Entra legacy mode).
use org_core::ApiError;
use serde_json::Value;

const CORE: &str = "urn:ietf:params:scim:schemas:core:2.0:User:";

fn invalid() -> ApiError {
    ApiError::bad_request("invalid_scim_patch", "Invalid user update")
}

fn field<'a>(v: &'a Value, key: &str) -> Result<Option<&'a Value>, ApiError> {
    let mut matches = v
        .as_object()
        .ok_or_else(invalid)?
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case(key));
    let value = matches.next().map(|(_, value)| value);
    if matches.next().is_some() {
        return Err(invalid());
    }
    Ok(value)
}

fn active_flag(value: &Value) -> Result<bool, ApiError> {
    match value {
        Value::Bool(enabled) => Ok(*enabled),
        Value::String(s) if s.eq_ignore_ascii_case("false") => Ok(false),
        Value::String(s) if s.eq_ignore_ascii_case("true") => Ok(true),
        _ => Err(invalid()),
    }
}

#[derive(Default)]
pub(super) struct UserUpdate {
    pub active: Option<bool>,
    pub display_name: Option<String>,
}

impl UserUpdate {
    fn assign(&mut self, path: &str, value: &Value) -> Result<(), ApiError> {
        let key = match path.get(..CORE.len()) {
            Some(prefix) if prefix.eq_ignore_ascii_case(CORE) => &path[CORE.len()..],
            _ => path,
        };
        if key.eq_ignore_ascii_case("active") {
            let flag = active_flag(value)?;
            // Never coalesce disable + enable into a successful no-op. Those
            // are distinct transitions and require two requests.
            if self.active.is_some_and(|other| other != flag) {
                return Err(invalid());
            }
            self.active = Some(flag);
        } else if key.eq_ignore_ascii_case("displayName") {
            self.display_name = Some(value.as_str().ok_or_else(invalid)?.to_owned());
        } else if key.to_ascii_lowercase().ends_with(":active") {
            return Err(invalid());
        }
        Ok(())
    }

    fn attributes(&mut self, obj: &Value) -> Result<(), ApiError> {
        for (key, value) in obj.as_object().ok_or_else(invalid)? {
            self.assign(key, value)?;
        }
        Ok(())
    }

    pub fn parse(body: &Value) -> Result<Self, ApiError> {
        let mut update = Self::default();
        update.attributes(body)?;
        if let Some(operations) = field(body, "Operations")? {
            let ops = operations.as_array().ok_or_else(invalid)?;
            if ops.is_empty() {
                return Err(invalid());
            }
            for operation in ops {
                let verb = field(operation, "op")?
                    .and_then(Value::as_str)
                    .ok_or_else(invalid)?;
                if !verb.eq_ignore_ascii_case("replace") && !verb.eq_ignore_ascii_case("add") {
                    return Err(invalid());
                }
                let value = field(operation, "value")?.ok_or_else(invalid)?;
                match field(operation, "path")? {
                    None => update.attributes(value)?,
                    Some(path) => {
                        let path = path.as_str().ok_or_else(invalid)?.trim();
                        if path.is_empty() {
                            update.attributes(value)?;
                        } else {
                            update.assign(path, value)?;
                        }
                    }
                }
            }
        }
        if update.active.is_none() && update.display_name.is_none() {
            return Err(invalid());
        }
        Ok(update)
    }
}
