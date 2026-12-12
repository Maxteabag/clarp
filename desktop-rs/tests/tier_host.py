"""Synthetic loopback routing catalog and live selections for the Slint check."""
import json
import time
from urllib.parse import urlparse

import fake_host as host

tiers = [
    {"id": "desk", "label": "Atelier", "default": True, "description": "Hidden detail"},
    {"id": "research", "label": "Nordlys", "supports_effort": True,
     "supported_efforts": ["low", "medium", "high"], "default_effort": "medium"},
    {"id": "quiet", "label": "Côte sud", "supports_effort": False, "supported_efforts": ["high"]},
]


class TierHandler(host.Handler):
    def reply(self, status, body):
        if self.path == "/server-info" and status == 200:
            body.update(host_mode="managed", routing_profiles=tiers)
            body["capabilities"]["features"].extend(["host_mode_managed", "agent_backend_transit"])
        return super().reply(status, body)

    def do_POST(self):
        if urlparse(self.path).path != "/agent-llm":
            return super().do_POST()
        if not self.authorized():
            return self.reply(401, {})
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        host.record({"method": "POST", "path": self.path, "body": body, "at": time.time()})
        tier = next((item for item in tiers if item["id"] == body["model"]), None)
        if tier is None or body["session"] != "rachel":
            return self.reply(400, {})
        with host.state_lock:
            host.agents[0].update(model=tier["id"], effort=body["effort"])
            host.agents[0].pop("model_label", None)
        return self.reply(200, {"ok": True})


if __name__ == "__main__":
    host.Handler = TierHandler
    host.model_options = {"providers": {"gateway": {"label": "Pod Gateway", "models": tiers}}}
    host.agents[0].update(backend="gateway", model="desk", model_label="Atelier bleu",
                          status_text="Gateway · desk", effort="high")
    host.agents[1].update(backend="gateway", model="missing-id", model_label="Pod Gateway",
                          status_text="Working · Managed_Gateway · private/retired · high")
    host.main()
