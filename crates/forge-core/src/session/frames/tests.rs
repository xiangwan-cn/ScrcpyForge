use super::*;
#[test]
fn long_idle_suspends_decoding_but_keeps_the_session_available() {
    let hub = Arc::new(FrameHub::new());
    {
        let mut activity = hub.activity.lock().unwrap();
        activity.state = SessionActivityState::Suspended;
        activity.idle_since = Some(Instant::now() - Duration::from_secs(120));
    }
    assert_eq!(hub.activity().0, SessionActivityState::Suspended);
    assert!(!hub.video_demand());
    let _lease = hub.acquire_frame_request();
    assert_eq!(hub.activity().0, SessionActivityState::Active);
    assert!(hub.video_demand());
}

#[test]
fn suspended_snapshot_and_script_wait_for_new_epoch() {
    let hub = Arc::new(FrameHub::new());
    let old_lease = hub.acquire_frame_request();
    let old_epoch = hub.demand_epoch();
    assert!(hub.publish_for_epoch(
        old_epoch,
        VideoFrame::new_i420(2, 2, vec![128; 6], 0).with_sequence(7),
    ));
    drop(old_lease);
    hub.activity.lock().unwrap().idle_since = Some(Instant::now() - Duration::from_secs(2));
    assert_eq!(hub.activity().0, SessionActivityState::Suspended);
    assert!(hub.latest().borrow().is_none());
    let _lease = hub.acquire_frame_request();
    assert!(!hub.publish_for_epoch(
        old_epoch,
        VideoFrame::new_i420(2, 2, vec![128; 6], 0).with_sequence(8),
    ));
    let generation = hub.begin_script();
    let (sender, mut receiver) = watch::channel(None);
    assert!(hub.attach_script_for_generation(sender, generation));
    assert!(hub.take_script_frame(generation, &mut receiver).is_none());
    let epoch = hub.advance_stream_epoch(hub.demand_epoch(), false).unwrap();
    assert!(hub.publish_for_epoch(
        epoch,
        VideoFrame::new_i420(2, 2, vec![128; 6], 0).with_sequence(9),
    ));
    let frame = hub.take_script_frame(generation, &mut receiver).unwrap();
    assert_eq!((frame.frame_seq, frame.video_epoch), (9, epoch));
}

#[test]
fn warm_preview_reactivation_preserves_epoch_and_latest_frame() {
    let hub = Arc::new(FrameHub::new());
    let lease = hub.acquire_preview();
    let epoch = hub.demand_epoch();
    assert!(hub.publish_for_epoch(
        epoch,
        VideoFrame::new_i420(2, 2, vec![128; 6], 0).with_sequence(7),
    ));
    drop(lease);
    assert_eq!(hub.activity().0, SessionActivityState::IdleGrace);
    let _warm = hub.acquire_preview();
    assert_eq!(hub.demand_epoch(), epoch);
    assert_eq!(hub.latest().borrow().as_ref().map(|f| f.frame_seq), Some(7));
}

#[test]
fn overwritten_pending_frames_are_counted_independently_of_rescans() {
    let hub = FrameHub::new();
    let generation = hub.begin_script();
    let epoch = hub.demand_epoch();
    let (sender, mut rx) = watch::channel(None);
    assert!(hub.attach_script_for_generation(sender, generation));
    for seq in 1..=3 {
        hub.publish_for_epoch(
            epoch,
            VideoFrame::new_i420(2, 2, vec![128; 6], 0).with_sequence(seq),
        );
    }
    let claimed = hub.take_script_frame(generation, &mut rx).unwrap();
    assert_eq!(claimed.frame_seq, 3);
    hub.record_script_for_generation(Duration::from_millis(1), 3, false, generation);
    for _ in 0..2 {
        assert_eq!(
            hub.take_script_frame(generation, &mut rx)
                .unwrap()
                .frame_seq,
            3
        );
        hub.record_script_for_generation(Duration::from_millis(1), 3, true, generation);
    }
    let metrics = hub.metrics_now();
    assert_eq!(
        (
            metrics.script_published,
            metrics.script_frames,
            metrics.script_rescans
        ),
        (3, 3, 2)
    );
    assert_eq!(metrics.dropped_script_frames, 2);
    hub.publish_for_epoch(
        epoch,
        VideoFrame::new_i420(2, 2, vec![128; 6], 0).with_sequence(4),
    );
    assert_eq!(hub.metrics_now().dropped_script_frames, 2);
    hub.publish_for_epoch(
        epoch,
        VideoFrame::new_i420(2, 2, vec![128; 6], 0).with_sequence(5),
    );
    assert_eq!(hub.metrics_now().dropped_script_frames, 3);
    assert_eq!(
        hub.take_script_frame(generation, &mut rx)
            .unwrap()
            .frame_seq,
        5
    );
}

#[test]
fn script_follows_captured_frames_without_a_second_rate_gate() {
    let hub = FrameHub::new();
    let generation = hub.begin_script();
    let epoch = hub.demand_epoch();
    let (sender, mut receiver) = watch::channel(None);
    assert!(hub.attach_script_for_generation(sender, generation));
    // A burst, even faster than the largest supported capture preset, must
    // not be suppressed by a separate script-profile timer.
    for seq in 1..=4 {
        assert!(hub.publish_for_epoch(
            epoch,
            VideoFrame::new_i420(2, 2, vec![128; 6], 0).with_sequence(seq),
        ));
        assert_eq!(
            hub.take_script_frame(generation, &mut receiver)
                .unwrap()
                .frame_seq,
            seq
        );
    }
    let metrics = hub.metrics_now();
    assert_eq!(metrics.script_published, 4);
    assert_eq!(metrics.dropped_script_frames, 0);
}

#[test]
fn latest_frame_is_injected_and_stale_generation_is_ignored() {
    let hub = FrameHub::new();
    let first_generation = hub.begin_script();
    assert!(hub.publish_for_epoch(
        hub.demand_epoch(),
        VideoFrame::new_i420(2, 2, vec![128; 6], 0).with_sequence(7),
    ));

    let (first_sender, mut first_receiver) = watch::channel::<Option<Arc<VideoFrame>>>(None);
    assert!(hub.attach_script_for_generation(first_sender, first_generation));
    assert_eq!(
        hub.take_script_frame(first_generation, &mut first_receiver)
            .as_ref()
            .map(|frame| frame.frame_seq),
        Some(7)
    );
    hub.record_script_for_generation(Duration::from_millis(1), 7, false, first_generation);
    assert_eq!(hub.metrics_now().script_frames, 1);

    let second_generation = hub.begin_script();
    let (second_sender, mut second_receiver) = watch::channel::<Option<Arc<VideoFrame>>>(None);
    assert!(hub.attach_script_for_generation(second_sender, second_generation));
    assert!(hub
        .take_script_frame(second_generation, &mut second_receiver)
        .is_some());
    hub.record_script_for_generation(Duration::from_millis(1), 7, false, first_generation);
    assert_eq!(hub.metrics_now().script_frames, 0);
    hub.record_script_for_generation(Duration::from_millis(1), 7, true, second_generation);
    let metrics = hub.metrics_now();
    assert_eq!(metrics.script_frames, 1);
    assert_eq!(metrics.script_rescans, 1);
}

#[test]
fn new_frame_hub_defaults_to_five_second_preview() {
    assert_eq!(FrameHub::new().preview_mode_now(), PreviewMode::FiveSeconds);
}

#[test]
fn preview_lease_controls_activity_and_video_demand() {
    let hub = Arc::new(FrameHub::new());
    assert!(!hub.video_demand());
    let lease = hub.acquire_preview();
    assert_eq!(hub.preview_leases(), 1);
    assert_eq!(hub.activity().0, SessionActivityState::Active);
    assert!(hub.video_demand());
    drop(lease);
    assert_eq!(hub.preview_leases(), 0);
    assert_eq!(hub.activity().0, SessionActivityState::IdleGrace);
    assert!(hub.video_demand());
}

#[test]
fn disabled_preview_lease_does_not_keep_decoder_active() {
    let hub = Arc::new(FrameHub::new());
    hub.set_preview_mode_now(PreviewMode::Off);
    let lease = hub.acquire_preview();
    assert_eq!(hub.preview_leases(), 1);
    assert_eq!(hub.activity().0, SessionActivityState::Suspended);
    assert!(!hub.video_demand());
    drop(lease);
}

#[test]
fn periodic_snapshot_releases_decoder_before_next_five_second_tick() {
    let hub = Arc::new(FrameHub::new());
    let request = hub.acquire_frame_request();
    drop(request);
    {
        let mut activity = hub.activity.lock().unwrap();
        assert_eq!(activity.idle_grace, SNAPSHOT_IDLE_GRACE);
        activity.idle_since = Some(Instant::now() - Duration::from_secs(2));
    }
    assert_eq!(hub.activity().0, SessionActivityState::Suspended);
    let stream = hub.acquire_preview();
    drop(hub.acquire_frame_request());
    assert_eq!(hub.activity().0, SessionActivityState::Active);
    drop(stream);
    assert_eq!(hub.activity.lock().unwrap().idle_grace, IDLE_GRACE);
}

#[tokio::test]
async fn frame_request_wakes_decoder_when_preview_is_off() {
    let hub = Arc::new(FrameHub::new());
    hub.set_preview_mode_now(PreviewMode::Off);
    let notify = hub.demand_notify();
    let wake = notify.notified();
    let lease = hub.acquire_frame_request();
    assert!(tokio::time::timeout(Duration::from_millis(50), wake)
        .await
        .is_ok());
    assert_eq!(hub.frame_requests(), 1);
    assert_eq!(hub.activity().0, SessionActivityState::Active);
    assert!(hub.video_demand());
    drop(lease);
    assert_eq!(hub.frame_requests(), 0);
    assert_eq!(hub.activity().0, SessionActivityState::IdleGrace);
}
