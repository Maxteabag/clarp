//! Authenticated admin operations. Keep status codes separate from server
//! text, which may contain personal data or single-use credentials.
use super::org::OrgHttpClient;
use clarp_core::org_client::{OrgApiRequest, OrgInviteCreated, console::*};
use serde_json::Value;

#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    Denied,
    Unavailable,
    Invalid,
}

type Result<T> = std::result::Result<T, Failure>;

fn rows<T>(object: Value, key: &str, parse: fn(&Value) -> Option<T>) -> Result<Vec<T>> {
    object[key]
        .as_array()
        .ok_or(Failure::Invalid)?
        .iter()
        .map(|v| parse(v).ok_or(Failure::Invalid))
        .collect()
}

impl OrgHttpClient {
    async fn console(
        &self,
        method: &'static str,
        path: &str,
        id: Option<&str>,
        body: Option<Value>,
        expected: u16,
    ) -> Result<Value> {
        let req = self
            .api
            .console_request(method, path, id, body)
            .ok_or(Failure::Invalid)?;
        self.console_response(req, expected).await
    }

    async fn console_response(&self, req: OrgApiRequest, expected: u16) -> Result<Value> {
        let (status, _, text) = self.send_raw(req).await.map_err(|_| Failure::Unavailable)?;
        match status {
            401 | 403 => Err(Failure::Denied),
            s if s != expected => Err(Failure::Unavailable),
            204 => Ok(Value::Null),
            _ => serde_json::from_str(&text).map_err(|_| Failure::Invalid),
        }
    }

    pub async fn members(&self) -> Result<Vec<Member>> {
        rows(
            self.console("GET", "/v1/users", None, None, 200).await?,
            "users",
            Member::parse,
        )
    }

    pub async fn invitations(&self) -> Result<Vec<Invitation>> {
        rows(
            self.console("GET", "/v1/invites", None, None, 200).await?,
            "invites",
            Invitation::parse,
        )
    }

    pub async fn invite(&self, invite: &Invite, org_id: &str) -> Result<OrgInviteCreated> {
        let body = invite.body().ok_or(Failure::Invalid)?;
        destination(self.api.base_url(), org_id).ok_or(Failure::Invalid)?;
        let response = self
            .console("POST", "/v1/invites", None, Some(body), 201)
            .await?;
        created(&response, self.api.base_url(), org_id).ok_or(Failure::Invalid)
    }

    pub async fn revoke_invitation(&self, id: &str) -> Result<()> {
        self.console("DELETE", "/v1/invites", Some(id), None, 204)
            .await?;
        Ok(())
    }

    pub async fn offboard_member(&self, id: &str) -> Result<()> {
        // Build the encoded user segment exactly as for PATCH.
        let mut req = self
            .api
            .console_request("POST", "/v1/users", Some(id), Some(serde_json::json!({})))
            .ok_or(Failure::Invalid)?;
        req.url.push_str("/offboard");
        self.console_response(req, 200).await?;
        Ok(())
    }

    pub async fn change_member(&self, id: &str, change: Change) -> Result<Member> {
        let body = change.body().ok_or(Failure::Invalid)?;
        let response = self
            .console("PATCH", "/v1/users", Some(id), Some(body), 200)
            .await?;
        Member::parse(&response["user"])
            .filter(|row| row.person.id == id)
            .ok_or(Failure::Invalid)
    }

    pub async fn usage(&self) -> Result<Vec<Usage>> {
        rows(
            self.console("GET", "/v1/usage/summary?window=30d", None, None, 200)
                .await?,
            "rows",
            Usage::parse,
        )
    }

    pub async fn budgets(&self) -> Result<Vec<Budget>> {
        rows(
            self.console("GET", "/v1/usage/budgets", None, None, 200)
                .await?,
            "budgets",
            Budget::parse,
        )
    }

    pub async fn put_budget(
        &self,
        target: &Target,
        amount: f64,
        mode: Enforcement,
    ) -> Result<Budget> {
        let body = target.body(amount, mode).ok_or(Failure::Invalid)?;
        let response = self
            .console("PUT", "/v1/usage/budgets", None, Some(body), 200)
            .await?;
        Budget::parse(&response["budget"])
            .filter(|row| &row.target == target)
            .ok_or(Failure::Invalid)
    }
}
