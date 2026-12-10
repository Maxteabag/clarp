use super::*;
use super::stream::*;
    

    #[test]
    fn pictures_fit_the_limits() {
        assert_eq!(fit_pixels(0, 0), (16, 16));
        assert_eq!(fit_pixels(1280, 720), (1280, 720));
        let (w, h) = fit_pixels(7680, 4320);
        assert!(w * h <= MAX_PIXELS && w > 3000, "{w}x{h}");
    }

    #[test]
    fn slab_cache_keeps_head_and_tail_hot_and_evicts_lru_within_budget() {
        let mut cache = SlabCache::new(1024);
        let scope_a = "https://host-a\0/media/clip.mp4";
        let scope_b = "https://host-b\0/media/clip.mp4";
        cache.insert(scope_a, 0, Arc::new(vec![1u8; 512]), Some(10_000));
        cache.insert(scope_a, 19, Arc::new(vec![2u8; 512]), Some(10_000));
        assert_eq!(cache.total_bytes, 1024);
        assert!(!cache.contains(scope_b, 0), "scopes must be isolated by base url + path");

        // Touch slab 0 (simulating MP4 seek back to mdat after reading tail moov),
        // then insert a third slab: LRU slab 19 must evict while slab 0 stays hot.
        let (head, total) = cache.get(scope_a, 0).expect("head slab cached");
        assert_eq!(head[0], 1);
        assert_eq!(total, Some(10_000));
        cache.insert(scope_a, 1, Arc::new(vec![3u8; 512]), Some(10_000));
        assert_eq!(cache.total_bytes, 1024);
        assert!(cache.contains(scope_a, 0), "recently used head slab remains cached");
        assert!(cache.contains(scope_a, 1), "newly inserted slab is cached");
        assert!(!cache.contains(scope_a, 19), "least-recently-used slab evicted");
    }
