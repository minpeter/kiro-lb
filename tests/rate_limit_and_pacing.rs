use kiro_lb::auth::{KiroAuth, Source};
use kiro_lb::errors::ErrorType;
use kiro_lb::pool::AccountManager;
use kiro_lb::settings::{self, TunableKey};
use kiro_lb::upstream::http::{
    account_concurrency_load, account_rpm_saturated, acquire_generation_slots, acquire_rpm_slot,
    concurrency_slot, concurrency_status, effective_rpm_burst, evict_account_pacing_state,
    parse_retry_after_seconds_with_cap, reset_concurrency, reset_rpm_buckets,
    sync_concurrency_limits, sync_rpm_limits, TokenBucket, TransportError,
};
use serde_json::json;
use std::collections::HashSet;
use std::sync::Once;
use std::time::{Duration, Instant};

static INIT: Once = Once::new();
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn init() {
    INIT.call_once(|| {
        let dir = std::env::temp_dir().join(format!(
            "kirolb-rate-pacing-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("DASHBOARD_DATA_DIR", &dir);
        kiro_lb::store::initialize().unwrap();
        settings::load_tunables();
    });
}

fn set_tunables(
    max_global: i64,
    max_account: i64,
    queue_timeout: i64,
    max_rpm: i64,
    burst: i64,
    min_spacing_ms: i64,
) {
    settings::set_tunable(&TunableKey::MaxConcurrency, &json!(max_global))
        .unwrap()
        .unwrap();
    settings::set_tunable(&TunableKey::MaxAccountConcurrency, &json!(max_account))
        .unwrap()
        .unwrap();
    settings::set_tunable(&TunableKey::QueueTimeoutSeconds, &json!(queue_timeout))
        .unwrap()
        .unwrap();
    settings::set_tunable(&TunableKey::MaxAccountRpm, &json!(max_rpm))
        .unwrap()
        .unwrap();
    settings::set_tunable(&TunableKey::AccountRpmBurst, &json!(burst))
        .unwrap()
        .unwrap();
    settings::set_tunable(
        &TunableKey::AccountMinRequestSpacingMs,
        &json!(min_spacing_ms),
    )
    .unwrap()
    .unwrap();
}

#[test]
fn default_tunables_enforce_safe_account_concurrency_and_rpm() {
    let cfg = kiro_lb::config::get();
    assert_eq!(cfg.default_max_account_concurrency, 2);
    assert_eq!(cfg.default_max_account_rpm, 30);
    assert_eq!(cfg.account_rate_limit_cooldown, 10);
    assert_eq!(cfg.account_rate_limit_max_cooldown, 300);

    let defaults = settings::Tunables::defaults();
    assert_eq!(defaults.max_concurrency, 0);
    assert_eq!(defaults.max_account_concurrency, 2);
    assert_eq!(defaults.queue_timeout_seconds, 30);
    assert_eq!(defaults.max_account_rpm, 30);
    assert_eq!(defaults.account_rpm_burst, 0);
    assert_eq!(defaults.account_min_request_spacing_ms, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrency_resize_in_place_prevents_over_admission_and_wakes_waiters() {
    let _serial = SERIAL.lock().await;
    init();
    set_tunables(0, 3, 1, 0, 0, 0);
    reset_concurrency();

    let account = "acct-resize";
    let p1 = concurrency_slot(account).await.unwrap();
    let p2 = concurrency_slot(account).await.unwrap();
    assert_eq!(account_concurrency_load(account), Some((2, 3)));

    // Lower cap to 1 while 2 permits are still held: no new request may enter
    // until both existing permits are released (no fresh-semaphore over-admission).
    settings::set_tunable(&TunableKey::MaxAccountConcurrency, &json!(1))
        .unwrap()
        .unwrap();
    sync_concurrency_limits();
    assert_eq!(account_concurrency_load(account), Some((2, 1)));

    let waiter_acct = account.to_owned();
    let waiter = tokio::spawn(async move { concurrency_slot(&waiter_acct).await });
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(!waiter.is_finished(), "waiter must block while 2 > 1 held");

    drop(p1);
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        !waiter.is_finished(),
        "waiter must still block while 1 >= 1 held"
    );

    // Raise cap to 2 while 1 is held: waiter must wake immediately.
    settings::set_tunable(&TunableKey::MaxAccountConcurrency, &json!(2))
        .unwrap()
        .unwrap();
    sync_concurrency_limits();
    let p3 = tokio::time::timeout(Duration::from_millis(300), waiter)
        .await
        .expect("raising limit must wake queued waiter")
        .unwrap()
        .unwrap();
    assert_eq!(account_concurrency_load(account), Some((2, 2)));

    drop(p2);
    drop(p3);
    assert_eq!(account_concurrency_load(account), Some((0, 2)));

    // Disabling cap (0) while a waiter is queued wakes it without leaking held slots.
    settings::set_tunable(&TunableKey::MaxAccountConcurrency, &json!(1))
        .unwrap()
        .unwrap();
    sync_concurrency_limits();
    let held = concurrency_slot(account).await.unwrap();
    let waiter2_acct = account.to_owned();
    let waiter2 = tokio::spawn(async move { concurrency_slot(&waiter2_acct).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    settings::set_tunable(&TunableKey::MaxAccountConcurrency, &json!(0))
        .unwrap()
        .unwrap();
    sync_concurrency_limits();
    let p4 = tokio::time::timeout(Duration::from_millis(300), waiter2)
        .await
        .expect("disabling cap must wake queued waiter")
        .unwrap()
        .unwrap();
    drop(held);
    drop(p4);
    assert_eq!(account_concurrency_load(account), None);
}

#[test]
fn token_bucket_enforces_burst_refill_and_min_spacing() {
    assert_eq!(effective_rpm_burst(0, 0), 0);
    assert_eq!(effective_rpm_burst(30, 0), 5);
    assert_eq!(effective_rpm_burst(1, 0), 1);
    assert_eq!(effective_rpm_burst(120, 0), 10);
    assert_eq!(effective_rpm_burst(30, 3), 3);

    let t0 = Instant::now();
    // 60 RPM = 1 token/sec, explicit burst = 2, no min spacing.
    let mut bucket = TokenBucket::new(t0, 2);
    assert_eq!(bucket.try_acquire(t0, 60, 2, Duration::ZERO), Ok(()));
    assert_eq!(bucket.try_acquire(t0, 60, 2, Duration::ZERO), Ok(()));

    let wait = bucket
        .try_acquire(t0, 60, 2, Duration::ZERO)
        .expect_err("3rd immediate request must wait");
    assert!((wait.as_secs_f64() - 1.0).abs() < 0.01, "wait={wait:?}");

    // Halfway refill is still not enough for a full token.
    let half = bucket
        .try_acquire(t0 + Duration::from_millis(500), 60, 2, Duration::ZERO)
        .expect_err("half-refilled bucket must still wait");
    assert!((half.as_secs_f64() - 0.5).abs() < 0.01, "half={half:?}");

    // Full second elapsed refills 1 token.
    assert_eq!(
        bucket.try_acquire(t0 + Duration::from_secs(1), 60, 2, Duration::ZERO),
        Ok(())
    );

    // Idle for a long time caps at burst capacity (2), never accumulating unbounded tokens.
    let t_later = t0 + Duration::from_secs(600);
    assert!((bucket.available_tokens(t_later, 60, 2) - 2.0).abs() < 1e-6);

    // Minimum inter-request spacing blocks even when tokens remain in burst.
    let mut spaced = TokenBucket::new(t0, 5);
    assert_eq!(
        spaced.try_acquire(t0, 60, 5, Duration::from_millis(250)),
        Ok(())
    );
    let spacing_wait = spaced
        .try_acquire(
            t0 + Duration::from_millis(100),
            60,
            5,
            Duration::from_millis(250),
        )
        .expect_err("min spacing must enforce delay");
    assert!(
        (spacing_wait.as_secs_f64() - 0.15).abs() < 0.01,
        "spacing_wait={spacing_wait:?}"
    );
    assert_eq!(
        spaced.try_acquire(
            t0 + Duration::from_millis(250),
            60,
            5,
            Duration::from_millis(250)
        ),
        Ok(())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rpm_pacer_enforces_timeout_wakes_on_setting_change_and_routes_around_saturated_account() {
    let _serial = SERIAL.lock().await;
    init();
    // 6 RPM (1 token per 10s), burst = 1, queue timeout = 1s.
    set_tunables(0, 2, 1, 6, 1, 0);
    reset_concurrency();

    let secret_account = "/var/private/kiro/token-secret.json";
    assert!(!account_rpm_saturated(secret_account));
    acquire_rpm_slot(secret_account).await.unwrap();
    assert!(account_rpm_saturated(secret_account));

    let status = concurrency_status();
    assert_eq!(status["rpm"]["maxAccountRpm"], 6);
    assert_eq!(status["rpm"]["burst"], 1);

    // Second request exceeds 1s queue timeout and returns 503 without leaking account id.
    let err = acquire_rpm_slot(secret_account).await.unwrap_err();
    match err {
        TransportError::Http {
            status: 503,
            detail,
        } => {
            assert!(detail.contains("per-account RPM slot"), "{detail}");
            assert!(!detail.contains(secret_account), "{detail}");
            assert!(!detail.contains("token-secret.json"), "{detail}");
        }
        other => panic!("expected 503 capacity error, got {other:?}"),
    }

    // Disabling RPM limit wakes a blocked pacer immediately when wait fits within timeout.
    set_tunables(0, 2, 15, 6, 1, 0);
    let wake_acct = "acct-rpm-wake".to_owned();
    acquire_rpm_slot(&wake_acct).await.unwrap();
    let waiter_acct = wake_acct.clone();
    let waiter = tokio::spawn(async move { acquire_rpm_slot(&waiter_acct).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!waiter.is_finished());
    settings::set_tunable(&TunableKey::MaxAccountRpm, &json!(0))
        .unwrap()
        .unwrap();
    sync_rpm_limits();
    tokio::time::timeout(Duration::from_millis(300), waiter)
        .await
        .expect("disabling RPM must wake waiter")
        .unwrap()
        .unwrap();

    // Shared deadline across concurrency + RPM pacing fails early without exceeding
    // queue_timeout_seconds and releases held concurrency permits on 503.
    set_tunables(0, 1, 1, 120, 1, 0); // 120 RPM = 0.5s refill, queue_timeout = 1s
    reset_concurrency();
    let shared_acct = "acct-shared-deadline";
    let held_permits = concurrency_slot(shared_acct).await.unwrap();
    assert_eq!(account_concurrency_load(shared_acct), Some((1, 1)));
    let releaser = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(650)).await;
        // Deplete the RPM bucket right before releasing concurrency so the waiter
        // sees wait (~0.5s) > remaining (~0.35s) under the shared 1s deadline.
        acquire_rpm_slot(shared_acct).await.unwrap();
        drop(held_permits);
    });
    let started = Instant::now();
    let shared_res = acquire_generation_slots(shared_acct).await;
    let elapsed = started.elapsed();
    releaser.await.unwrap();
    match shared_res {
        Err(TransportError::Http {
            status: 503,
            detail,
        }) => {
            assert!(detail.contains("per-account RPM slot"), "{detail}");
        }
        Err(other) => panic!("expected 503 shared-deadline error, got {other:?}"),
        Ok(_) => panic!("expected 503 shared-deadline error, got permits"),
    }
    assert!(
        elapsed >= Duration::from_millis(600) && elapsed < Duration::from_millis(1200),
        "shared deadline should fail early after concurrency wait without a second 1s wait, took {elapsed:?}"
    );
    assert_eq!(
        account_concurrency_load(shared_acct),
        Some((0, 1)),
        "concurrency permit must be released when RPM pacing fails"
    );
    evict_account_pacing_state(shared_acct);
    assert!(!account_rpm_saturated(shared_acct));

    // Pool routing yields an RPM-saturated pinned account to an idle sibling.
    set_tunables(0, 2, 1, 6, 1, 0);
    reset_rpm_buckets();
    let http = reqwest::Client::new();
    let pool = AccountManager::new(http.clone());
    let sources = vec![
        json!({
            "type": "internal",
            "id": "rpm-a",
            "credential": {
                "refreshToken": "r-a",
                "accessToken": "a-a",
                "expiresAt": "2999-01-01T00:00:00Z",
                "profileArn": "arn:aws:codewhisperer:us-east-1:123456789012:profile/A",
                "region": "us-east-1"
            }
        }),
        json!({
            "type": "internal",
            "id": "rpm-b",
            "credential": {
                "refreshToken": "r-b",
                "accessToken": "a-b",
                "expiresAt": "2999-01-01T00:00:00Z",
                "profileArn": "arn:aws:codewhisperer:us-east-1:123456789012:profile/B",
                "region": "us-east-1"
            }
        }),
    ];
    kiro_lb::store::with(|c| kiro_lb::store::replace_account_sources(c, &sources, true)).unwrap();
    pool.load_credentials();
    for id in ["rpm-a", "rpm-b"] {
        let acct = pool.get(id).unwrap();
        *acct.auth.lock() = Some(std::sync::Arc::new(
            KiroAuth::new(
                Source::Ephemeral(id.into()),
                "us-east-1",
                None,
                http.clone(),
            )
            .unwrap(),
        ));
        acct.models
            .update(vec![json!({"modelId": "claude-sonnet-5.5"})]);
    }
    settings::set_tunable(&TunableKey::LoadBalancing, &json!("session"))
        .unwrap()
        .unwrap();
    pool.pin_session(Some(99), "rpm-a");
    acquire_rpm_slot("rpm-a").await.unwrap();
    assert!(account_rpm_saturated("rpm-a"));
    assert!(!account_rpm_saturated("rpm-b"));

    let chosen = pool
        .next_account("claude-sonnet-5.5", &HashSet::new(), Some(99))
        .await
        .expect("idle sibling must be chosen");
    assert_eq!(chosen.id, "rpm-b");

    // Removing an account cleans up its RPM bucket so it does not leak in status.
    let removed_label = kiro_lb::pool::account_label("rpm-a");
    assert!(concurrency_status()["rpm"]["accounts"]
        .get(&removed_label)
        .is_some());
    pool.remove_account("rpm-a");
    assert!(!account_rpm_saturated("rpm-a"));
    assert!(concurrency_status()["rpm"]["accounts"]
        .get(&removed_label)
        .is_none());

    // Spacing-only limit (rpm = 0, min_spacing > 0) reports spacing in 503 detail.
    set_tunables(0, 2, 1, 0, 0, 5_000);
    reset_rpm_buckets();
    acquire_rpm_slot("acct-spacing-only").await.unwrap();
    let spacing_err = acquire_rpm_slot("acct-spacing-only").await.unwrap_err();
    match spacing_err {
        TransportError::Http {
            status: 503,
            detail,
        } => {
            assert!(detail.contains("per-account RPM slot"), "{detail}");
            assert!(detail.contains("5000ms min spacing"), "{detail}");
            assert!(!detail.contains("0 RPM limit"), "{detail}");
        }
        other => panic!("expected 503 spacing error, got {other:?}"),
    }

    reset_concurrency();
}

#[test]
fn retry_after_parsing_supports_amz_ms_seconds_and_http_date() {
    let mut headers = reqwest::header::HeaderMap::new();
    let now_epoch = 1_700_000_000.0; // Tue, 14 Nov 2023 22:13:20 GMT

    // IMF-fixdate 45 seconds in the future.
    headers.insert(
        "retry-after",
        "Tue, 14 Nov 2023 22:14:05 GMT".parse().unwrap(),
    );
    let parsed = parse_retry_after_seconds_with_cap(&headers, 300.0, now_epoch).unwrap();
    assert!((parsed - 45.0).abs() < 1e-6, "parsed={parsed}");

    // Clamped to max cap.
    let clamped = parse_retry_after_seconds_with_cap(&headers, 20.0, now_epoch).unwrap();
    assert!((clamped - 20.0).abs() < 1e-6, "clamped={clamped}");

    // Past HTTP-date is ignored.
    headers.insert(
        "retry-after",
        "Tue, 14 Nov 2023 22:13:00 GMT".parse().unwrap(),
    );
    assert_eq!(
        parse_retry_after_seconds_with_cap(&headers, 300.0, now_epoch),
        None
    );

    // Numeric seconds > 10s honored up to account cap.
    headers.insert("retry-after", "75".parse().unwrap());
    assert_eq!(
        parse_retry_after_seconds_with_cap(&headers, 300.0, now_epoch),
        Some(75.0)
    );

    // x-amz-retry-after (ms) takes precedence when positive integer.
    headers.insert("x-amz-retry-after", "25000".parse().unwrap());
    assert_eq!(
        parse_retry_after_seconds_with_cap(&headers, 300.0, now_epoch),
        Some(25.0)
    );

    // Invalid calendar dates and extreme/overflowing years are rejected safely.
    headers.remove("x-amz-retry-after");
    for bad in [
        "Sat, 31 Feb 2026 00:00:00 GMT",
        "Fri, 29 Feb 2025 00:00:00 GMT",
        "Thu, 31 Apr 2026 00:00:00 GMT",
        "Mon, 01 Jan 999999999999999999 00:00:00 GMT",
        "Mon, 01 Jan -9223372036854775808 00:00:00 GMT",
    ] {
        headers.insert("retry-after", bad.parse().unwrap());
        assert_eq!(
            parse_retry_after_seconds_with_cap(&headers, 300.0, now_epoch),
            None,
            "bad date should be rejected: {bad}"
        );
    }

    // Valid leap day is accepted.
    let feb28_2028 = 1_835_308_800.0; // Mon, 28 Feb 2028 00:00:00 GMT
    headers.insert(
        "retry-after",
        "Tue, 29 Feb 2028 00:01:00 GMT".parse().unwrap(),
    );
    assert_eq!(
        parse_retry_after_seconds_with_cap(&headers, 90_000.0, feb28_2028),
        Some(86_460.0)
    );
}

#[test]
fn adaptive_429_backoff_formula_honors_retry_after_exponential_jitter_and_cap() {
    // 1st hit, no Retry-After: base=10, jitter=0.2 => [8, 12]
    assert_eq!(
        AccountManager::compute_rate_limit_cooldown(1, None, 10.0, 300.0, 0.2, 0.0),
        8.0
    );
    assert_eq!(
        AccountManager::compute_rate_limit_cooldown(1, None, 10.0, 300.0, 0.2, 0.5),
        10.0
    );
    assert_eq!(
        AccountManager::compute_rate_limit_cooldown(1, None, 10.0, 300.0, 0.2, 1.0),
        12.0
    );

    // 1st hit WITH Retry-After honors the server hint (both smaller and larger), clamped to max.
    assert_eq!(
        AccountManager::compute_rate_limit_cooldown(1, Some(3.0), 10.0, 300.0, 0.2, 0.5),
        3.0
    );
    assert_eq!(
        AccountManager::compute_rate_limit_cooldown(1, Some(45.0), 10.0, 300.0, 0.2, 0.5),
        45.0
    );
    assert_eq!(
        AccountManager::compute_rate_limit_cooldown(1, Some(999.0), 10.0, 300.0, 0.2, 0.5),
        300.0
    );

    // Consecutive hits double exponentially up to cap: 10 -> 20 -> 40 -> 80 -> 160 -> 300.
    let expected = [10.0, 20.0, 40.0, 80.0, 160.0, 300.0, 300.0];
    for (i, want) in expected.iter().enumerate() {
        let got = AccountManager::compute_rate_limit_cooldown(
            (i + 1) as u32,
            None,
            10.0,
            300.0,
            0.0,
            0.5,
        );
        assert_eq!(got, *want, "streak={}", i + 1);
    }

    // Repeated 429s with a small static Retry-After still obey exponential backoff,
    // while a larger Retry-After wins.
    assert_eq!(
        AccountManager::compute_rate_limit_cooldown(3, Some(5.0), 10.0, 300.0, 0.0, 0.5),
        40.0
    );
    assert_eq!(
        AccountManager::compute_rate_limit_cooldown(3, Some(90.0), 10.0, 300.0, 0.0, 0.5),
        90.0
    );

    // Non-finite inputs never poison the computed cooldown with NaN.
    let non_finite = AccountManager::compute_rate_limit_cooldown(
        2,
        Some(f64::NAN),
        10.0,
        300.0,
        f64::NAN,
        f64::NAN,
    );
    assert!(
        non_finite.is_finite() && non_finite == 20.0,
        "got {non_finite}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn pool_adaptive_429_escalates_honors_retry_after_decays_and_recovers_on_success() {
    let _serial = SERIAL.lock().await;
    init();

    let http = reqwest::Client::new();
    let pool = AccountManager::new(http.clone());
    let sources = vec![json!({
        "type": "internal",
        "id": "rl-acct",
        "credential": {
            "refreshToken": "r-1",
            "accessToken": "a-1",
            "expiresAt": "2999-01-01T00:00:00Z",
            "profileArn": "arn:aws:codewhisperer:us-east-1:123456789012:profile/RL",
            "region": "us-east-1"
        }
    })];
    kiro_lb::store::with(|c| kiro_lb::store::replace_account_sources(c, &sources, true)).unwrap();
    pool.load_credentials();
    let acct = pool.get("rl-acct").unwrap();

    // 1. Bare HTTP 429 without a specific Kiro reason still uses adaptive rate-limit cooldown
    //    and leaves circuit-breaker `failures` untouched.
    let before = kiro_lb::store::now_f64();
    assert!(pool.commit_failure_with_retry_after(
        &acct,
        "claude-sonnet-5.5",
        ErrorType::Recoverable,
        429,
        None,
        Some("Too Many Requests"),
        Some(35.0),
    ));
    {
        let s = acct.state.lock();
        assert_eq!(s.failures, 0);
        assert_eq!(s.consecutive_rate_limits, 1);
        assert!(
            s.rate_limited_until >= before + 34.0 && s.rate_limited_until <= before + 37.0,
            "expected ~35s Retry-After cooldown, got delta={}",
            s.rate_limited_until - before
        );
    }

    // 2. Simultaneous in-flight 429s arriving during an active cooldown do NOT
    //    escalate the streak; they leave rate_limited_until untouched unless a
    //    larger explicit Retry-After arrives.
    let prev_until = acct.state.lock().rate_limited_until;
    assert!(pool.commit_failure_with_retry_after(
        &acct,
        "claude-sonnet-5.5",
        ErrorType::Recoverable,
        429,
        Some("USER_REQUEST_RATE_EXCEEDED"),
        Some("throttled"),
        None,
    ));
    {
        let s = acct.state.lock();
        assert_eq!(
            s.consecutive_rate_limits, 1,
            "simultaneous 429 during active cooldown must not escalate streak"
        );
        assert_eq!(s.rate_limited_until, prev_until);
    }

    // A smaller explicit Retry-After during active cooldown neither shortens nor escalates.
    assert!(pool.commit_failure_with_retry_after(
        &acct,
        "claude-sonnet-5.5",
        ErrorType::Recoverable,
        429,
        Some("USER_REQUEST_RATE_EXCEEDED"),
        Some("throttled"),
        Some(5.0),
    ));
    {
        let s = acct.state.lock();
        assert_eq!(s.consecutive_rate_limits, 1);
        assert_eq!(s.rate_limited_until, prev_until);
    }

    // A larger explicit Retry-After during active cooldown extends the window
    // while still keeping streak at 1.
    let before_ext = kiro_lb::store::now_f64();
    assert!(pool.commit_failure_with_retry_after(
        &acct,
        "claude-sonnet-5.5",
        ErrorType::Recoverable,
        429,
        Some("USER_REQUEST_RATE_EXCEEDED"),
        Some("throttled"),
        Some(60.0),
    ));
    {
        let s = acct.state.lock();
        assert_eq!(s.consecutive_rate_limits, 1);
        assert!(
            s.rate_limited_until >= before_ext + 59.0 && s.rate_limited_until <= before_ext + 62.0,
            "larger Retry-After should extend active cooldown to ~60s, got delta={}",
            s.rate_limited_until - before_ext
        );
    }

    // 3. A subsequent 429 AFTER cooldown expiry DOES escalate to streak 2 (~20s +/- 20% = 16..24s),
    //    and another after expiry escalates to streak 3 (~40s +/- 20% = 32..48s).
    acct.state.lock().rate_limited_until = 0.0;
    let t2 = kiro_lb::store::now_f64();
    assert!(pool.commit_failure_with_retry_after(
        &acct,
        "claude-sonnet-5.5",
        ErrorType::Recoverable,
        429,
        Some("USER_REQUEST_RATE_EXCEEDED"),
        Some("throttled"),
        None,
    ));
    {
        let s = acct.state.lock();
        assert_eq!(s.consecutive_rate_limits, 2);
        let delta = s.rate_limited_until - t2;
        assert!(
            (15.5..=24.5).contains(&delta),
            "streak 2 expected 16..24s jittered cooldown, got {delta:.2}s"
        );
    }

    acct.state.lock().rate_limited_until = 0.0;
    let t3 = kiro_lb::store::now_f64();
    assert!(pool.commit_failure_with_retry_after(
        &acct,
        "claude-sonnet-5.5",
        ErrorType::Recoverable,
        429,
        Some("USER_REQUEST_RATE_EXCEEDED"),
        Some("throttled"),
        None,
    ));
    {
        let s = acct.state.lock();
        assert_eq!(s.consecutive_rate_limits, 3);
        let delta = s.rate_limited_until - t3;
        assert!(
            (31.0..=49.0).contains(&delta),
            "streak 3 expected 32..48s jittered cooldown, got {delta:.2}s"
        );
    }

    // 4. Clean recovery on success clears streak and cooldown completely.
    assert!(pool.commit_success(&acct, "claude-sonnet-5.5", None));
    {
        let s = acct.state.lock();
        assert_eq!(s.consecutive_rate_limits, 0);
        assert_eq!(s.rate_limited_until, 0.0);
        assert_eq!(s.last_rate_limit_at, 0.0);
    }

    // 5. INSUFFICIENT_MODEL_CAPACITY uses a flat base cooldown without escalating
    //    the account-wide consecutive_rate_limits streak across repeated episodes.
    for attempt in 0..3 {
        acct.state.lock().rate_limited_until = 0.0;
        let t_cap = kiro_lb::store::now_f64();
        assert!(pool.commit_failure_with_retry_after(
            &acct,
            "claude-sonnet-5.5",
            ErrorType::Recoverable,
            429,
            Some("INSUFFICIENT_MODEL_CAPACITY"),
            Some("model overloaded"),
            None,
        ));
        let s = acct.state.lock();
        assert_eq!(
            s.consecutive_rate_limits, 0,
            "INSUFFICIENT_MODEL_CAPACITY attempt {attempt} must not escalate streak"
        );
        let delta = s.rate_limited_until - t_cap;
        assert!(
            (9.5..=11.0).contains(&delta),
            "INSUFFICIENT_MODEL_CAPACITY attempt {attempt} expected flat 10s base cooldown, got {delta:.2}s"
        );
    }

    // 6. After clean recovery, a new account-level 429 starts back at streak 1 (~10s +/- 20%).
    acct.state.lock().rate_limited_until = 0.0;
    let t_fresh = kiro_lb::store::now_f64();
    assert!(pool.commit_failure_with_retry_after(
        &acct,
        "claude-sonnet-5.5",
        ErrorType::Recoverable,
        429,
        Some("CREDIT_CONSUMPTION_RATE_EXCEEDED"),
        Some("throttled"),
        None,
    ));
    {
        let s = acct.state.lock();
        assert_eq!(s.consecutive_rate_limits, 1);
        let delta = s.rate_limited_until - t_fresh;
        assert!(
            (7.5..=12.5).contains(&delta),
            "post-recovery streak 1 expected 8..12s cooldown, got {delta:.2}s"
        );
    }

    // 7. Quiet-window decay resets an old streak without needing an intervening success.
    {
        let mut s = acct.state.lock();
        s.consecutive_rate_limits = 5;
        s.last_rate_limit_at = kiro_lb::store::now_f64() - 10_000.0;
        s.rate_limited_until = 0.0;
    }
    let t_decayed = kiro_lb::store::now_f64();
    assert!(pool.commit_failure_with_retry_after(
        &acct,
        "claude-sonnet-5.5",
        ErrorType::Recoverable,
        429,
        Some("USER_REQUEST_RATE_EXCEEDED"),
        Some("throttled"),
        None,
    ));
    {
        let s = acct.state.lock();
        assert_eq!(s.consecutive_rate_limits, 1);
        let delta = s.rate_limited_until - t_decayed;
        assert!(
            (7.5..=12.5).contains(&delta),
            "quiet-window decayed streak 1 expected 8..12s cooldown, got {delta:.2}s"
        );
    }

    // 8. Quota exhaustion reasons on 429 still route to quota quarantine, not rate-limit cooldown.
    acct.state.lock().rate_limited_until = 0.0;
    assert!(pool.commit_failure_with_retry_after(
        &acct,
        "claude-sonnet-5.5",
        ErrorType::Recoverable,
        429,
        Some("DAILY_REQUEST_COUNT"),
        Some("daily quota"),
        Some(5.0),
    ));
    {
        let s = acct.state.lock();
        assert!(s.quota_exhausted_until > kiro_lb::store::now_f64());
        assert_eq!(s.rate_limited_until, 0.0);
    }
}
