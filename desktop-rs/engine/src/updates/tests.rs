use super::*;
    

    #[test]
    fn transient_caches_enforce_entry_and_byte_caps() {
        let mut u = Updates::default();
        for i in 0..(MAX_JOB_DETAILS_ENTRIES + 8) {
            u.put_job_detail(format!("job-{i}"), Ok(Object::new()));
        }
        assert_eq!(u.job_details.len(), MAX_JOB_DETAILS_ENTRIES);
        assert!(!u.job_details.contains_key("job-0"));
        assert!(u.job_details.contains_key(&format!("job-{}", MAX_JOB_DETAILS_ENTRIES + 7)));

        for i in 0..(MAX_ARTIFACT_BYTES_ENTRIES + 4) {
            u.put_artifact_bytes(format!("preview:a-{i}"), Ok(vec![1u8; 1024]));
        }
        assert_eq!(u.artifact_bytes.len(), MAX_ARTIFACT_BYTES_ENTRIES);
        assert_eq!(u.artifact_bytes_total, MAX_ARTIFACT_BYTES_ENTRIES * 1024);
        assert!(u.take_artifact_bytes("preview:a-0").is_none());
        assert!(u.take_artifact_bytes(&format!("preview:a-{}", MAX_ARTIFACT_BYTES_ENTRIES + 3)).is_some());
        assert_eq!(u.artifact_bytes_total, (MAX_ARTIFACT_BYTES_ENTRIES - 1) * 1024);

        for i in 0..(MAX_STATUS_ENTRIES + 10) {
            u.put_artifact_status(format!("a-{i}"), ("ok".into(), StatusTone::Success));
            u.put_job_outcome(format!("j-{i}"), "Stopped".into());
        }
        assert_eq!(u.artifact_status.len(), MAX_STATUS_ENTRIES);
        assert_eq!(u.job_outcomes.len(), MAX_STATUS_ENTRIES);

        u.clear_transient_caches();
        assert!(u.job_details.is_empty());
        assert!(u.artifact_bytes.is_empty());
        assert_eq!(u.artifact_bytes_total, 0);
        assert!(u.artifact_status.is_empty());
        assert!(u.job_outcomes.is_empty());
    }
