use anyhow::{bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::TideConfig;
use crate::engine::{run_mount_engine, MountRuntimeArgs, ReadyHandle};
use crate::ipc::{
    discovery_path_for, find_active_discovery, send_ipc_request, InstanceDiscovery, StatusSnapshot,
};
use crate::placeholder::sync_placeholders;
use crate::sync_root::{register_sync_root, unregister_sync_root};

fn wait_for_status<F>(disc: &InstanceDiscovery, timeout: Duration, pred: F) -> Result<StatusSnapshot>
where
    F: Fn(&StatusSnapshot) -> bool,
{
    let deadline = Instant::now() + timeout;
    let mut last_snap: Option<StatusSnapshot> = None;
    while Instant::now() < deadline {
        let (code, body) = send_ipc_request(disc, "GET", "/api/status")?;
        if code == 200 {
            let snap: StatusSnapshot = serde_json::from_str(&body)
                .with_context(|| format!("failed to parse /api/status: {}", body))?;
            if pred(&snap) {
                return Ok(snap);
            }
            last_snap = Some(snap);
        }
        thread::sleep(Duration::from_millis(120));
    }
    bail!(
        "Timed out waiting for /api/status condition; last={:?}",
        last_snap
    )
}

fn spawn_engine(
    cfg: TideConfig,
    can_restart: bool,
) -> Result<(ReadyHandle, Arc<AtomicBool>, thread::JoinHandle<Result<String>>)> {
    let ext_shutdown = Arc::new(AtomicBool::new(false));
    let ext_bg = Arc::clone(&ext_shutdown);
    let (ready_tx, ready_rx) = mpsc::channel();
    let handle = thread::Builder::new()
        .name("phase8-test-engine".into())
        .spawn(move || {
            run_mount_engine(MountRuntimeArgs {
                cfg,
                config_path: None,
                enable_file_logging: false,
                verbose: false,
                stop_file: None,
                reconcile_trigger: None,
                evict_trigger: None,
                external_shutdown: ext_bg,
                can_restart,
                on_ready: Some(Box::new(move |r| {
                    let _ = ready_tx.send(r);
                })),
            })
        })?;
    let ready = ready_rx
        .recv_timeout(Duration::from_secs(10))
        .context("engine did not become ready within 10s")?;
    Ok((ready, ext_shutdown, handle))
}

fn run_gates(sandbox: &Path) -> Result<()> {
    let cold_dir = sandbox.join("cold");
    let sync_dir = sandbox.join("sync");
    let _ = fs::remove_dir_all(sandbox);
    fs::create_dir_all(&cold_dir)?;
    fs::create_dir_all(&sync_dir)?;

    fs::write(cold_dir.join("seed.sav"), b"save-data")?;
    fs::write(cold_dir.join("movie.mkv"), vec![0xABu8; 4096])?;

    register_sync_root(&sync_dir)?;
    let _ = sync_placeholders(&cold_dir, &sync_dir)?;

    let res = (|| -> Result<()> {
        // Gate 1: reload-rules rejected (409) when no rules_file is configured
        println!("[P8 Gate 1] Verifying reload-rules returns 409 when rules_file is unset...");
        let mut cfg_no_rules = TideConfig::default();
        cfg_no_rules.mount.cold_store = Some(cold_dir.clone());
        cfg_no_rules.mount.sync_root = Some(sync_dir.clone());
        cfg_no_rules.mount.rules_file = None;
        cfg_no_rules.reconcile.interval_secs = 0;
        cfg_no_rules.cache.evict_interval_secs = 0;

        let (ready1, _ext1, h1) = spawn_engine(cfg_no_rules.clone(), false)?;
        let disc1 = find_active_discovery(Some(&sync_dir))?;
        assert_eq!(disc1.port, ready1.discovery_port);
        let (c_409, body_409) = send_ipc_request(&disc1, "POST", "/api/actions/reload-rules")?;
        if c_409 != 409 {
            bail!(
                "Gate 1 FAIL: expected 409 when rules_file is unset, got {} ({})",
                c_409,
                body_409
            );
        }
        let (r_409, _) = send_ipc_request(&disc1, "POST", "/api/actions/restart")?;
        if r_409 != 409 {
            bail!(
                "Gate 1 FAIL: expected 409 for /api/actions/restart when can_restart=false, got {}",
                r_409
            );
        }
        let (c_stop1, _) = send_ipc_request(&disc1, "POST", "/api/actions/shutdown")?;
        assert_eq!(c_stop1, 202);
        let _ = h1.join().map_err(|_| anyhow::anyhow!("engine1 panicked"))??;
        if ready1.discovery_path.exists() {
            bail!("Gate 1 FAIL: discovery file not removed after shutdown");
        }
        println!("[P8 Gate 1] PASS");

        // Gate 2: Real end-to-end reload-rules (success + failure preserving previous rules)
        println!("[P8 Gate 2] Verifying live reload-rules through real engine loop...");
        let rules_path = sandbox.join("rules.toml");
        fs::write(&rules_path, "[pin]\nextensions = [\".sav\"]\n")?;

        let mut cfg = TideConfig::default();
        cfg.mount.cold_store = Some(cold_dir.clone());
        cfg.mount.sync_root = Some(sync_dir.clone());
        cfg.mount.rules_file = Some(rules_path.clone());
        cfg.reconcile.interval_secs = 0;
        cfg.cache.evict_interval_secs = 0;

        let (ready, _ext, handle) = spawn_engine(cfg, false)?;
        let disc = find_active_discovery(Some(&sync_dir))?;

        let s0 = wait_for_status(&disc, Duration::from_secs(5), |s| {
            s.rules.pin_extensions == vec!["sav"]
        })?;
        assert_eq!(s0.rules_reload_seq, 0);
        assert!(s0.last_rules_reload_error.is_none());

        fs::write(
            &rules_path,
            "[pin]\nextensions = [\".sav\", \".cfg\"]\n",
        )?;
        let (cr, _) = send_ipc_request(&disc, "POST", "/api/actions/reload-rules")?;
        assert_eq!(cr, 202);

        let s1 = wait_for_status(&disc, Duration::from_secs(5), |s| s.rules_reload_seq >= 1)?;
        if s1.last_rules_reload_error.is_some()
            || s1.rules.pin_extensions != vec!["sav", "cfg"]
        {
            bail!("Gate 2 FAIL: unexpected rules after reload: {:?}", s1.rules);
        }

        // Remove rules.toml and reload again -> must record error AND preserve previous rules
        fs::remove_file(&rules_path)?;
        let (cr_fail, _) = send_ipc_request(&disc, "POST", "/api/actions/reload-rules")?;
        assert_eq!(cr_fail, 202);
        let s2 = wait_for_status(&disc, Duration::from_secs(5), |s| s.rules_reload_seq >= 2)?;
        if s2.last_rules_reload_error.is_none() {
            bail!("Gate 2 FAIL: expected last_rules_reload_error when rules.toml missing");
        }
        if s2.rules.pin_extensions != vec!["sav", "cfg"] {
            bail!("Gate 2 FAIL: previous rules were not preserved on reload error");
        }
        println!("[P8 Gate 2] PASS");

        // Gate 3: Real end-to-end reconcile, evict & timeseries?window= via HTTP IPC
        println!("[P8 Gate 3] Verifying reconcile, evict & timeseries?window= via HTTP IPC...");
        let new_cold = cold_dir.join("cold_added.txt");
        fs::write(&new_cold, b"added-via-cold")?;
        let (c_rec, _) = send_ipc_request(&disc, "POST", "/api/actions/reconcile")?;
        assert_eq!(c_rec, 202);
        let s_rec = wait_for_status(&disc, Duration::from_secs(8), |s| {
            s.last_reconcile.is_some()
        })?;
        assert!(sync_dir.join("cold_added.txt").exists());
        assert_eq!(s_rec.cold_store_health, "healthy");

        // Trigger real CFAPI hydration and verify CF_CONNECT_FLAG_REQUIRE_PROCESS_INFO attribution
        let hydrated_bytes = fs::read(sync_dir.join("movie.mkv"))?;
        assert_eq!(hydrated_bytes.len(), 4096);
        let s_proc = wait_for_status(&disc, Duration::from_secs(5), |s| {
            s.top_fetch_processes.iter().any(|p| p.xfer_bytes >= 4096)
        })?;
        println!(
            "[P8 Gate 3] Live process attribution: {:?}",
            s_proc.top_fetch_processes
        );

        let (c_ev, _) = send_ipc_request(&disc, "POST", "/api/actions/evict")?;
        assert_eq!(c_ev, 202);
        let _s_ev = wait_for_status(&disc, Duration::from_secs(8), |s| s.last_evict.is_some())?;

        let (c_ts, body_ts) = send_ipc_request(&disc, "GET", "/api/timeseries?window=10m")?;
        assert_eq!(c_ts, 200);
        let _: Vec<serde_json::Value> = serde_json::from_str(&body_ts)?;
        println!("[P8 Gate 3] PASS");

        // Gate 4: Graceful IPC shutdown & stale-PID discovery cleanup
        println!("[P8 Gate 4] Verifying IPC shutdown & stale-PID cleanup...");
        let (c_stop, _) = send_ipc_request(&disc, "POST", "/api/actions/shutdown")?;
        assert_eq!(c_stop, 202);
        let _ = handle.join().map_err(|_| anyhow::anyhow!("engine panicked"))??;
        if ready.discovery_path.exists() {
            bail!("Gate 4 FAIL: discovery JSON not cleaned up on shutdown");
        }

        let fake_sr = PathBuf::from(r"E:\TideCache\.fake_stale_pid_test");
        let stale_path = discovery_path_for(&fake_sr);
        if let Some(parent) = stale_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let stale_disc = InstanceDiscovery {
            pid: 999_999,
            guid_short: "deaddeaddeaddead".into(),
            entry_path: None,
            sync_root: fake_sr.clone(),
            cold_store: cold_dir.clone(),
            port: 1,
            token: "dead".into(),
            started_at_ms: 0,
        };
        fs::write(&stale_path, serde_json::to_string_pretty(&stale_disc)?)?;
        let stale_res = find_active_discovery(Some(&fake_sr));
        if stale_res.is_ok() || stale_path.exists() {
            bail!("Gate 4 FAIL: stale discovery file was not removed");
        }
        println!("[P8 Gate 4] PASS");

        // Gate 5: Restart IPC action when can_restart=true (tray-supervised mode)
        // + cross-session single-instance discovery hit + clean immediate remount without 0x8007017A
        println!("[P8 Gate 5] Verifying /api/actions/restart, active discovery & clean remount...");
        let (ready5, _ext5, h5) = spawn_engine(cfg_no_rules.clone(), true)?;
        let disc5 = find_active_discovery(Some(&sync_dir))?;
        assert_eq!(disc5.pid, std::process::id());
        let s5 = wait_for_status(&disc5, Duration::from_secs(5), |s| s.can_restart)?;
        if !s5.can_restart {
            bail!("Gate 5 FAIL: /api/status did not report can_restart=true");
        }
        let (c_restart, _) = send_ipc_request(&disc5, "POST", "/api/actions/restart")?;
        if c_restart != 202 {
            bail!("Gate 5 FAIL: expected 202 for /api/actions/restart, got {}", c_restart);
        }
        let _ = h5.join().map_err(|_| anyhow::anyhow!("engine5 panicked"))??;
        if !ready5.metrics.restart_requested() {
            bail!("Gate 5 FAIL: restart_requested flag was not set");
        }
        if ready5.discovery_path.exists() {
            bail!("Gate 5 FAIL: discovery JSON not cleaned up on restart");
        }

        // Simulate tidecache-tray's `continue 'service` remount immediately after restart
        std::thread::sleep(Duration::from_millis(250));
        let (ready5b, _ext5b, h5b) = spawn_engine(cfg_no_rules, true)?;
        let disc5b = find_active_discovery(Some(&sync_dir))?;
        assert_ne!(disc5b.port, disc5.port, "remounted IPC should bind cleanly");
        let (c_stop5b, _) = send_ipc_request(&disc5b, "POST", "/api/actions/shutdown")?;
        assert_eq!(c_stop5b, 202);
        let _ = h5b.join().map_err(|_| anyhow::anyhow!("engine5b panicked"))??;
        if ready5b.discovery_path.exists() {
            bail!("Gate 5 FAIL: discovery JSON not cleaned up after remounted shutdown");
        }
        println!("[P8 Gate 5] PASS");
        Ok(())
    })();

    let _ = unregister_sync_root(&sync_dir);
    let _ = fs::remove_dir_all(sandbox);
    res
}

pub fn run_phase8_test(sandbox_dir: &Path) -> Result<()> {
    println!("=== Phase 8 End-to-End IPC Closed-Loop Verification ===");
    run_gates(sandbox_dir)?;
    println!("=== Phase 8 ALL 5 GATES PASS ===");
    Ok(())
}
