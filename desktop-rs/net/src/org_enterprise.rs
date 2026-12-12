//! Enterprise HTTP operations on [`OrgHttpClient`]:
//! - Org Discovery (`GET /.well-known/pod-org.json`)
//! - User Managed Host Provisioning (`POST /v1/me/host`)
//! - Org & Group Skills CRUD (`GET/POST/PUT/DELETE /v1/skills`)
//! - Org & Group MCP Servers CRUD (`GET/POST/PUT/DELETE /v1/mcp/servers`)
//! - Org & Group Model Routing (`GET/PUT /v1/routing/org`, `/v1/groups/{slug}/routing`)
//! - Managed Hosts Registry (`GET/POST/DELETE /v1/managed-hosts`)

use clarp_core::org_client::{
    self, OrgCreateManagedHost, OrgDiscovery, OrgManagedHost, OrgMcpServer, OrgRegisterMcpServer,
    OrgRoutingPolicy, OrgSkill, OrgUpsertSkill, ProvisionedManagedHost,
};

use super::org::OrgHttpClient;
use std::time::{Duration, Instant};

impl OrgHttpClient {
    pub async fn discover_org(&self) -> Result<OrgDiscovery, String> {
        let (_, _, obj) = self.send_object(self.api.discover_org()).await?;
        Ok(org_client::parse_org_discovery(&obj))
    }

    pub async fn provision_my_host(&self) -> Result<ProvisionedManagedHost, String> {
        // Only this explicit server receipt allows a replay. Keep the same
        // member and origin, and let cancellation drop the in-flight retry.
        let request = self.api.provision_my_host();
        let limit = Instant::now() + Duration::from_secs(120);
        let mut delay = Duration::from_secs(1);
        loop {
            let (status, etag, body) = self.send_raw(request.clone()).await?;
            if status == 503
                && Instant::now() + delay < limit
                && serde_json::from_str::<serde_json::Value>(&body)
                    .is_ok_and(|value| value["error"] == "host_preparing")
            {
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(8));
                continue;
            }
            let (_, _, obj) = Self::decode_object(status, etag, body)?;
            return Ok(org_client::parse_provisioned_managed_host(&obj));
        }
    }

    pub async fn list_skills_scoped(&self, scope: Option<&str>) -> Result<Vec<OrgSkill>, String> {
        let (_, _, obj) = self.send_object(self.api.list_skills_scoped(scope)).await?;
        Ok(org_client::parse_skills_list(&obj))
    }

    pub async fn upsert_skill(&self, req: &OrgUpsertSkill) -> Result<OrgSkill, String> {
        let (_, _, obj) = self.send_object(self.api.upsert_skill(req)).await?;
        let mut skill = org_client::parse_skill(&obj);
        if skill.content.is_empty() {
            skill.content = req.content.clone();
        }
        Ok(skill)
    }

    pub async fn delete_skill(&self, id: &str) -> Result<(), String> {
        let _ = self.send_object(self.api.delete_skill(id)).await?;
        Ok(())
    }

    pub async fn list_mcp_servers_scoped(
        &self,
        scope: Option<&str>,
    ) -> Result<Vec<OrgMcpServer>, String> {
        let (_, _, obj) = self
            .send_object(self.api.list_mcp_servers_scoped(scope))
            .await?;
        Ok(org_client::parse_mcp_servers_list(&obj))
    }

    pub async fn update_mcp_server(
        &self,
        id: &str,
        server: &OrgRegisterMcpServer,
    ) -> Result<OrgMcpServer, String> {
        let (_, _, obj) = self
            .send_object(self.api.update_mcp_server(id, server))
            .await?;
        Ok(org_client::parse_mcp_server(&obj))
    }

    pub async fn delete_mcp_server(&self, id: &str) -> Result<(), String> {
        let _ = self.send_object(self.api.delete_mcp_server(id)).await?;
        Ok(())
    }

    pub async fn get_org_routing(&self) -> Result<OrgRoutingPolicy, String> {
        let (_, _, obj) = self.send_object(self.api.get_org_routing()).await?;
        Ok(org_client::parse_routing_policy(&obj))
    }

    pub async fn set_org_routing(&self, policy: &OrgRoutingPolicy) -> Result<OrgRoutingPolicy, String> {
        let (_, _, obj) = self.send_object(self.api.set_org_routing(policy)).await?;
        let parsed = org_client::parse_routing_policy(&obj);
        if parsed.profiles.is_empty() && parsed.gateway_url.is_empty() {
            Ok(policy.clone())
        } else {
            Ok(parsed)
        }
    }

    pub async fn get_group_routing(&self, slug: &str) -> Result<OrgRoutingPolicy, String> {
        let (_, _, obj) = self.send_object(self.api.get_group_routing(slug)).await?;
        Ok(org_client::parse_routing_policy(&obj))
    }

    pub async fn set_group_routing(
        &self,
        slug: &str,
        policy: &OrgRoutingPolicy,
    ) -> Result<OrgRoutingPolicy, String> {
        let (_, _, obj) = self
            .send_object(self.api.set_group_routing(slug, policy))
            .await?;
        let parsed = org_client::parse_routing_policy(&obj);
        if parsed.profiles.is_empty() && parsed.gateway_url.is_empty() {
            Ok(policy.clone())
        } else {
            Ok(parsed)
        }
    }

    pub async fn list_managed_hosts(&self) -> Result<Vec<OrgManagedHost>, String> {
        let (_, _, obj) = self.send_object(self.api.list_managed_hosts()).await?;
        Ok(org_client::parse_managed_hosts_list(&obj))
    }

    pub async fn create_managed_host(
        &self,
        req: &OrgCreateManagedHost,
    ) -> Result<OrgManagedHost, String> {
        let (_, _, obj) = self
            .send_object(self.api.create_managed_host(req))
            .await?;
        Ok(org_client::parse_managed_host(&obj))
    }

    pub async fn delete_managed_host(&self, id: &str) -> Result<(), String> {
        let _ = self.send_object(self.api.delete_managed_host(id)).await?;
        Ok(())
    }
}
