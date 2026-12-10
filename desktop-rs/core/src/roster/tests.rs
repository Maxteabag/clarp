use serde_json::json;

use super::*;
    

    #[test]
    fn suppress_ops_tracks_changes_and_sidebar_rows_omits_heavy_json_vecs() {
        let mut roster = Roster::new();
        roster.suppress_ops();
        let snapshot = json!({
            "agents": [{
                "agent_id": "a1",
                "session": "rachel",
                "persona": "Rachel",
                "backend": "claude",
                "latest_state": "idle",
                "alive": true,
                "last_activity": 1000,
                "schedules": [{"title": "Nightly", "cron": "0 3 * * *"}],
                "mcp_servers": [{"name": "github"}]
            }]
        });
        roster.apply_snapshot(snapshot.as_object().unwrap());
        assert!(roster.take_ops().is_empty(), "suppressed ops emit no AgentRow clones");
        roster.mark_unread("rachel");
        assert!(roster.take_changed(), "mutation still sets changed flag");
        assert!(!roster.take_changed(), "take_changed resets flag");

        let sidebar = roster.sidebar_rows();
        assert_eq!(sidebar.len(), 1);
        assert_eq!(sidebar[0].session, "rachel");
        assert!(sidebar[0].unread);
        assert!(sidebar[0].schedules.is_empty());
        assert!(sidebar[0].mcp_servers.is_empty());

        let full = roster.present_session("rachel").unwrap();
        assert_eq!(full.schedules.len(), 1);
        assert_eq!(full.mcp_servers.len(), 1);
    }
