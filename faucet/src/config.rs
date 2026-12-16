//! Startup configuration for the `faucet` binary.
//!
//! Precedence: CLI flags > `FAUCET_*` environment variables > built-in
//! defaults. Environment variables let container/orchestrator manifests pass
//! settings (including mounted secret-file paths) without exposing a long
//! command line; private key material itself is never accepted via env vars,
//! only paths to 0600 JSON key files injected by the runtime.

use std::path::PathBuf;
use std::time::Duration;

use crate::pudge::{PudgeConfig, CKB_SHANNONS};
use crate::sender::SenderConfig;

#[derive(Debug, Clone)]
pub struct FaucetConfig {
    pub db: String,
    /// True when `--db` or `FAUCET_DB` was explicitly set (real mode requires it).
    pub db_explicit: bool,
    pub addr: String,
    pub trusted_proxy_hops: u8,
    pub stats_enabled: bool,
    pub sender_on: bool,
    pub sender: SenderConfig,
    /// True when `--sender-poll-ms` or `FAUCET_SENDER_POLL_MS` was explicitly set.
    pub poll_explicit: bool,
    #[cfg(feature = "local-mock")]
    pub mock_seed: String,
    #[cfg(feature = "local-mock")]
    pub mock_ckb_inputs: u32,
    #[cfg(feature = "local-mock")]
    pub mock_cwbtc_inputs: u32,
    pub real_ckb: bool,
    pub real_cwbtc: bool,
    pub pudge: PudgeConfig,
    /// True when `--pudge-secrets` or `FAUCET_PUDGE_SECRETS` was explicitly set.
    pub pudge_secrets_explicit: bool,
    pub pudge_cwbtc_secrets: Option<PathBuf>,
    pub pudge_cwbtc_max_fee_shannons: Option<u64>,
    pub help: bool,
}

impl FaucetConfig {
    pub fn from_args_and_env(args: Vec<String>) -> Result<Self, String> {
        Self::from_sources(args, &|name| std::env::var(name).ok())
    }

    /// Resolve configuration from CLI arguments and an injectable env lookup
    /// (kept pure so tests never mutate process-global environment variables).
    pub fn from_sources(
        args: Vec<String>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, String> {
        let get = |name: &str| env(name).filter(|v| !v.trim().is_empty());
        let parse = |name: &str, v: &str| -> Result<u64, String> {
            v.parse::<u64>()
                .map_err(|_| format!("invalid integer {name}={v:?}"))
        };
        let parse_bool = |name: &str| -> Result<Option<bool>, String> {
            let Some(raw) = get(name) else { return Ok(None) };
            match raw.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => Ok(Some(true)),
                "0" | "false" | "no" | "off" => Ok(Some(false)),
                _ => Err(format!(
                    "invalid boolean {name}={raw:?} (expected true/false or 1/0)"
                )),
            }
        };

        let mut cfg = Self {
            db: get("FAUCET_DB").unwrap_or_else(|| "faucet.db".into()),
            db_explicit: get("FAUCET_DB").is_some(),
            addr: get("FAUCET_ADDR").unwrap_or_else(|| "127.0.0.1:3000".into()),
            trusted_proxy_hops: 0,
            stats_enabled: parse_bool("FAUCET_STATS_ENABLED")?.unwrap_or(false),
            sender_on: !parse_bool("FAUCET_NO_SENDER")?.unwrap_or(false),
            sender: SenderConfig::default(),
            poll_explicit: false,
            #[cfg(feature = "local-mock")]
            mock_seed: get("FAUCET_MOCK_SEED").unwrap_or_else(|| "faucet-local-demo".into()),
            #[cfg(feature = "local-mock")]
            mock_ckb_inputs: 8,
            #[cfg(feature = "local-mock")]
            mock_cwbtc_inputs: 8,
            // Standard/release builds ONLY run real Pudge mode; an explicit
            // FAUCET_REAL_CKB=false fails closed instead of falling back to mock.
            #[cfg(not(feature = "local-mock"))]
            real_ckb: {
                if parse_bool("FAUCET_REAL_CKB")? == Some(false) {
                    return Err(
                        "FAUCET_REAL_CKB=false is not supported in this build: the production binary only runs real Pudge mode (rebuild with --features local-mock for local simulation)".into(),
                    );
                }
                true
            },
            #[cfg(feature = "local-mock")]
            real_ckb: parse_bool("FAUCET_REAL_CKB")?.unwrap_or(false),
            real_cwbtc: parse_bool("FAUCET_REAL_CWBTC")?.unwrap_or(false),
            pudge: PudgeConfig::default(),
            pudge_secrets_explicit: false,
            pudge_cwbtc_secrets: get("FAUCET_PUDGE_CWBTC_SECRETS").map(PathBuf::from),
            pudge_cwbtc_max_fee_shannons: None,
            help: false,
        };

        #[cfg(not(feature = "local-mock"))]
        for name in [
            "FAUCET_MOCK_SEED",
            "FAUCET_MOCK_CKB_INPUTS",
            "FAUCET_MOCK_CWBTC_INPUTS",
            "FAUCET_SENDER_CONFIRM_MS",
        ] {
            if get(name).is_some() {
                return Err(format!(
                    "{name} is only available in local-mock builds (--features local-mock)"
                ));
            }
        }

        if let Some(v) = get("FAUCET_SENDER_MAX_RECIPIENTS") {
            cfg.sender.max_recipients = parse("FAUCET_SENDER_MAX_RECIPIENTS", &v)? as usize;
        }
        if let Some(v) = get("FAUCET_SENDER_POLL_MS") {
            cfg.sender.poll_interval = Duration::from_millis(parse("FAUCET_SENDER_POLL_MS", &v)?);
            cfg.poll_explicit = true;
        }
        #[cfg(feature = "local-mock")]
        if let Some(v) = get("FAUCET_SENDER_CONFIRM_MS") {
            cfg.sender.confirm_after = Duration::from_millis(parse("FAUCET_SENDER_CONFIRM_MS", &v)?);
        }
        #[cfg(feature = "local-mock")]
        if let Some(v) = get("FAUCET_MOCK_CKB_INPUTS") {
            cfg.mock_ckb_inputs = u32::try_from(parse("FAUCET_MOCK_CKB_INPUTS", &v)?)
                .map_err(|_| format!("FAUCET_MOCK_CKB_INPUTS out of u32 range: {v:?}"))?;
        }
        #[cfg(feature = "local-mock")]
        if let Some(v) = get("FAUCET_MOCK_CWBTC_INPUTS") {
            cfg.mock_cwbtc_inputs = u32::try_from(parse("FAUCET_MOCK_CWBTC_INPUTS", &v)?)
                .map_err(|_| format!("FAUCET_MOCK_CWBTC_INPUTS out of u32 range: {v:?}"))?;
        }
        if let Some(v) = get("FAUCET_PUDGE_SECRETS") {
            cfg.pudge.secrets_path = PathBuf::from(v);
            cfg.pudge_secrets_explicit = true;
        }
        if let Some(v) = get("FAUCET_PUDGE_RPC") {
            cfg.pudge.rpc = v;
        }
        if let Some(v) = get("FAUCET_PUDGE_INDEXER") {
            cfg.pudge.indexer = v;
        }
        if let Some(v) = get("FAUCET_PUDGE_MAX_FEE_CKB") {
            cfg.pudge.max_fee_shannons = parse_ckb(&v)?;
        }
        if let Some(v) = get("FAUCET_PUDGE_CWBTC_MAX_FEE_CKB") {
            cfg.pudge_cwbtc_max_fee_shannons = Some(parse_ckb(&v)?);
        }
        if let Some(v) = get("FAUCET_PUDGE_CONFIRMATIONS") {
            cfg.pudge.min_confirmations = parse("FAUCET_PUDGE_CONFIRMATIONS", &v)?.max(1);
        }

        let mut hops = get("FAUCET_TRUSTED_PROXY_HOPS");
        let mut args = args.into_iter();
        while let Some(a) = args.next() {
            let mut value = |flag: &str| args.next().ok_or_else(|| format!("{flag} needs a value"));
            match a.as_str() {
                "--db" => {
                    cfg.db = value("--db")?;
                    cfg.db_explicit = true;
                }
                "--addr" => cfg.addr = value("--addr")?,
                "--trusted-proxy-hops" => hops = Some(value("--trusted-proxy-hops")?),
                "--no-sender" => cfg.sender_on = false,
                "--sender-max-recipients" => {
                    let v = value("--sender-max-recipients")?;
                    cfg.sender.max_recipients = v.parse::<usize>().map_err(|_| format!("invalid integer for --sender-max-recipients: {v:?}"))?;
                }
                "--sender-poll-ms" => {
                    let v = value("--sender-poll-ms")?;
                    cfg.sender.poll_interval = Duration::from_millis(v.parse::<u64>().map_err(|_| format!("invalid integer for --sender-poll-ms: {v:?}"))?);
                    cfg.poll_explicit = true;
                }
                "--sender-confirm-ms" => {
                    #[cfg(not(feature = "local-mock"))]
                    return Err("--sender-confirm-ms is only available in local-mock builds (--features local-mock)".into());
                    #[cfg(feature = "local-mock")]
                    {
                        let v = value("--sender-confirm-ms")?;
                        cfg.sender.confirm_after = Duration::from_millis(v.parse::<u64>().map_err(|_| format!("invalid integer for --sender-confirm-ms: {v:?}"))?);
                    }
                }
                "--mock-seed" => {
                    #[cfg(not(feature = "local-mock"))]
                    return Err("--mock-seed is only available in local-mock builds (--features local-mock)".into());
                    #[cfg(feature = "local-mock")]
                    {
                        cfg.mock_seed = value("--mock-seed")?;
                    }
                }
                "--mock-ckb-inputs" => {
                    #[cfg(not(feature = "local-mock"))]
                    return Err("--mock-ckb-inputs is only available in local-mock builds (--features local-mock)".into());
                    #[cfg(feature = "local-mock")]
                    {
                        let v = value("--mock-ckb-inputs")?;
                        cfg.mock_ckb_inputs = v.parse::<u32>().map_err(|_| format!("invalid integer for --mock-ckb-inputs: {v:?}"))?;
                    }
                }
                "--mock-cwbtc-inputs" => {
                    #[cfg(not(feature = "local-mock"))]
                    return Err("--mock-cwbtc-inputs is only available in local-mock builds (--features local-mock)".into());
                    #[cfg(feature = "local-mock")]
                    {
                        let v = value("--mock-cwbtc-inputs")?;
                        cfg.mock_cwbtc_inputs = v.parse::<u32>().map_err(|_| format!("invalid integer for --mock-cwbtc-inputs: {v:?}"))?;
                    }
                }
                "--real-ckb" => cfg.real_ckb = true,
                "--real-cwbtc" => cfg.real_cwbtc = true,
                "--pudge-cwbtc-secrets" => {
                    cfg.pudge_cwbtc_secrets = Some(PathBuf::from(value("--pudge-cwbtc-secrets")?));
                }
                "--pudge-cwbtc-max-fee-ckb" => {
                    cfg.pudge_cwbtc_max_fee_shannons = Some(parse_ckb(&value("--pudge-cwbtc-max-fee-ckb")?)?);
                }
                "--pudge-rpc" => cfg.pudge.rpc = value("--pudge-rpc")?,
                "--pudge-indexer" => cfg.pudge.indexer = value("--pudge-indexer")?,
                "--pudge-secrets" => {
                    cfg.pudge.secrets_path = PathBuf::from(value("--pudge-secrets")?);
                    cfg.pudge_secrets_explicit = true;
                }
                "--pudge-max-fee-ckb" => {
                    cfg.pudge.max_fee_shannons = parse_ckb(&value("--pudge-max-fee-ckb")?)?;
                }
                "--pudge-confirmations" => {
                    let v = value("--pudge-confirmations")?;
                    // 0 would allow spending a tip-block cell; require at least 1.
                    cfg.pudge.min_confirmations = v.parse::<u64>().map_err(|_| format!("invalid integer for --pudge-confirmations: {v:?}"))?.max(1);
                }
                "--help" | "-h" => cfg.help = true,
                other => return Err(format!("unknown argument {other:?}")),
            }
        }
        // Preserve the original CLI contract: --help prints usage without
        // requiring real-mode --db / key files to be present.
        if cfg.help {
            return Ok(cfg);
        }
        if let Some(raw) = hops {
            cfg.trusted_proxy_hops = raw.trim().parse::<u8>().map_err(|_| {
                "invalid --trusted-proxy-hops / FAUCET_TRUSTED_PROXY_HOPS (expected 0..255)".to_string()
            })?;
        }
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<(), String> {
        if self.real_ckb {
            if !self.db_explicit {
                return Err(
                    "real Pudge CKB mode requires an explicit dedicated --db PATH or FAUCET_DB (refusing the default faucet.db)".into(),
                );
            }
            if !self.pudge_secrets_explicit {
                return Err("real Pudge CKB mode requires an explicit --pudge-secrets PATH or FAUCET_PUDGE_SECRETS (0600, gitignored)".into());
            }
        }
        if self.real_cwbtc && !self.real_ckb {
            return Err("--real-cwbtc / FAUCET_REAL_CWBTC requires --real-ckb / FAUCET_REAL_CKB (real Pudge mode)".into());
        }
        // Unused cWBTC key path / fee cap (e.g. passed by compose.yaml while
        // FAUCET_REAL_CWBTC=false) are ignored until real cWBTC is enabled;
        // enabling --real-cwbtc without a key path is still rejected below.
        if self.real_cwbtc && self.pudge_cwbtc_secrets.is_none() {
            return Err("real Pudge cWBTC mode requires an explicit --pudge-cwbtc-secrets PATH or FAUCET_PUDGE_CWBTC_SECRETS (0600, gitignored)".into());
        }
        Ok(())
    }

    pub fn cwbtc_pudge_config(&self) -> PudgeConfig {
        let mut cwbtc = self.pudge.clone();
        if let Some(path) = &self.pudge_cwbtc_secrets {
            cwbtc.secrets_path = path.clone();
        }
        if let Some(fee) = self.pudge_cwbtc_max_fee_shannons {
            cwbtc.max_fee_shannons = fee;
        }
        cwbtc
    }
}

/// Parse a decimal CKB amount (up to 8 fractional digits) into shannons.
pub fn parse_ckb(s: &str) -> Result<u64, String> {
    let (int_part, frac_part) = match s.split_once('.') {
        Some((i, f)) => (i, f),
        None => (s, ""),
    };
    if int_part.is_empty()
        || !int_part.bytes().all(|b| b.is_ascii_digit())
        || frac_part.len() > 8
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(format!("invalid CKB amount {s:?}"));
    }
    let shannons: u64 = int_part
        .parse::<u64>()
        .map_err(|_| format!("invalid CKB amount {s:?}"))?
        .checked_mul(CKB_SHANNONS)
        .ok_or_else(|| format!("CKB amount out of range {s:?}"))?;
    let frac: u64 = if frac_part.is_empty() {
        0
    } else {
        frac_part.parse::<u64>().map_err(|_| format!("invalid CKB amount {s:?}"))?
            * 10u64.pow(8 - frac_part.len() as u32)
    };
    shannons
        .checked_add(frac)
        .ok_or_else(|| format!("CKB amount out of range {s:?}"))
}

/// Render `--help` for the compiled feature set. Standard builds only list
/// the real Pudge entry points; `local-mock` builds append the simulation flags.
pub fn usage() -> String {
    #[cfg(feature = "local-mock")]
    return format!("{USAGE}{MOCK_USAGE}");
    #[cfg(not(feature = "local-mock"))]
    USAGE.to_string()
}

pub const USAGE: &str = "\
Usage (real Pudge CKB-only): faucet --db PATH --pudge-secrets PATH \
[--addr HOST:PORT] [--trusted-proxy-hops N] [--no-sender] \
[--pudge-rpc URL] [--pudge-indexer URL] [--pudge-max-fee-ckb X] \
[--pudge-confirmations N] [--sender-max-recipients N] [--sender-poll-ms N]\n\
Real Pudge CKB + cWBTC:     faucet --real-cwbtc --db PATH \
--pudge-secrets PATH --pudge-cwbtc-secrets PATH \
[--pudge-cwbtc-max-fee-ckb X]\n\
Standard/release builds run real Pudge mode only: an explicit --db / FAUCET_DB \
and 0600 --pudge-secrets / FAUCET_PUDGE_SECRETS are always required.\n\
Every flag also accepts a FAUCET_* environment variable (CLI flags win):\n\
  FAUCET_DB, FAUCET_ADDR, FAUCET_STATS_ENABLED (default false), FAUCET_NO_SENDER, FAUCET_TRUSTED_PROXY_HOPS (default 0),\n\
  FAUCET_SENDER_MAX_RECIPIENTS, FAUCET_SENDER_POLL_MS,\n\
  FAUCET_REAL_CKB (accepted as true for compatibility; real mode is always on),\n\
  FAUCET_REAL_CWBTC, FAUCET_PUDGE_SECRETS, FAUCET_PUDGE_CWBTC_SECRETS,\n\
  FAUCET_PUDGE_RPC, FAUCET_PUDGE_INDEXER,\n\
  FAUCET_PUDGE_MAX_FEE_CKB, FAUCET_PUDGE_CWBTC_MAX_FEE_CKB, FAUCET_PUDGE_CONFIRMATIONS\n\
Boolean env vars accept true/false or 1/0. Secret env vars hold mounted 0600\n\
JSON key-file paths only; raw private keys are never read from env vars.";

#[cfg(feature = "local-mock")]
const MOCK_USAGE: &str = "\n\
Local mock (enabled with --features local-mock only):\n\
  omit --real-ckb / FAUCET_REAL_CKB to run the deterministic local mock sender\n\
  [--sender-confirm-ms N] [--mock-seed S] [--mock-ckb-inputs N] [--mock-cwbtc-inputs N]\n\
  Env: FAUCET_MOCK_SEED, FAUCET_MOCK_CKB_INPUTS, FAUCET_MOCK_CWBTC_INPUTS,\n\
       FAUCET_SENDER_CONFIRM_MS";

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| map.get(k).cloned()
    }

    #[cfg(feature = "local-mock")]
    #[test]
    fn defaults_preserve_local_mock_startup() {
        let cfg = FaucetConfig::from_sources(vec![], &env_of(&[])).unwrap();
        assert_eq!(cfg.db, "faucet.db");
        assert!(!cfg.db_explicit);
        assert_eq!(cfg.addr, "127.0.0.1:3000");
        assert!(cfg.sender_on);
        assert!(!cfg.real_ckb);
        assert!(!cfg.real_cwbtc);
        assert_eq!(cfg.sender.poll_interval, Duration::from_millis(500));
        assert!(usage().contains("--mock-seed"));
    }

    #[cfg(not(feature = "local-mock"))]
    #[test]
    fn prod_defaults_require_real_db_and_secrets_and_hide_mock_help() {
        let err = FaucetConfig::from_sources(vec![], &env_of(&[])).unwrap_err();
        assert!(err.contains("explicit dedicated --db"), "unexpected: {err}");

        // --help short-circuits validation without requiring db or key files.
        let help = FaucetConfig::from_sources(vec!["--help".into()], &env_of(&[])).unwrap();
        assert!(help.help);
        assert!(!usage().to_ascii_lowercase().contains("mock"), "prod help leaked mock usage: {}", usage());

        // Explicit FAUCET_REAL_CKB=false fails closed instead of running mock.
        let err = FaucetConfig::from_sources(
            vec![],
            &env_of(&[("FAUCET_DB", "/data/real.db"), ("FAUCET_PUDGE_SECRETS", "/run/secrets/ckb.json"), ("FAUCET_REAL_CKB", "false")]),
        )
        .unwrap_err();
        assert!(err.contains("FAUCET_REAL_CKB=false"), "unexpected: {err}");

        // Mock-only flags and env vars are rejected with an explicit boundary error.
        for flag in ["--mock-seed", "--mock-ckb-inputs", "--mock-cwbtc-inputs", "--sender-confirm-ms"] {
            let err = FaucetConfig::from_sources(
                vec![flag.into(), "1".into()],
                &env_of(&[("FAUCET_DB", "/data/real.db"), ("FAUCET_PUDGE_SECRETS", "/run/secrets/ckb.json")]),
            )
            .unwrap_err();
            assert!(err.contains("local-mock"), "{flag}: unexpected {err}");
        }
        let err = FaucetConfig::from_sources(
            vec![],
            &env_of(&[("FAUCET_DB", "/data/real.db"), ("FAUCET_PUDGE_SECRETS", "/run/secrets/ckb.json"), ("FAUCET_MOCK_SEED", "x")]),
        )
        .unwrap_err();
        assert!(err.contains("FAUCET_MOCK_SEED"), "unexpected: {err}");
    }

    #[test]
    fn dual_asset_env_config_enables_real_mode_and_dedicated_db() {
        let cfg = FaucetConfig::from_sources(
            vec![],
            &env_of(&[
                ("FAUCET_DB", "/var/lib/faucet/pudge-dual.db"),
                ("FAUCET_ADDR", "0.0.0.0:3000"),
                ("FAUCET_REAL_CKB", "true"),
                ("FAUCET_REAL_CWBTC", "1"),
                ("FAUCET_PUDGE_SECRETS", "/run/secrets/ckb-hot.json"),
                ("FAUCET_PUDGE_CWBTC_SECRETS", "/run/secrets/cwbtc-hot.json"),
                ("FAUCET_PUDGE_RPC", "http://host.docker.internal:18114"),
                ("FAUCET_PUDGE_INDEXER", "http://host.docker.internal:18114"),
                ("FAUCET_PUDGE_MAX_FEE_CKB", "0.01"),
                ("FAUCET_PUDGE_CWBTC_MAX_FEE_CKB", "0.02"),
                ("FAUCET_PUDGE_CONFIRMATIONS", "0"), // clamped to >= 1
                ("FAUCET_SENDER_POLL_MS", "10000"),
            ]),
        )
        .unwrap();
        assert!(cfg.db_explicit);
        assert!(cfg.poll_explicit);
        assert!(cfg.real_ckb && cfg.real_cwbtc);
        assert_eq!(cfg.db, "/var/lib/faucet/pudge-dual.db");
        assert_eq!(cfg.addr, "0.0.0.0:3000");
        assert_eq!(cfg.pudge.max_fee_shannons, CKB_SHANNONS / 100);
        assert_eq!(cfg.pudge.min_confirmations, 1);
        assert_eq!(cfg.sender.poll_interval, Duration::from_secs(10));
        let cw = cfg.cwbtc_pudge_config();
        assert_eq!(cw.secrets_path, PathBuf::from("/run/secrets/cwbtc-hot.json"));
        assert_eq!(cw.max_fee_shannons, 2 * CKB_SHANNONS / 100);
        assert_eq!(cw.rpc, "http://host.docker.internal:18114");
    }

    #[test]
    fn cli_flags_override_env_and_disable_sender() {
        let cfg = FaucetConfig::from_sources(
            vec![
                "--addr".into(), "127.0.0.1:3999".into(),
                "--no-sender".into(),
                "--sender-poll-ms".into(), "250".into(),
                "--pudge-max-fee-ckb".into(), "0.005".into(),
            ],
            &env_of(&[
                ("FAUCET_ADDR", "0.0.0.0:3000"),
                ("FAUCET_REAL_CKB", "true"),
                ("FAUCET_DB", "/data/real.db"),
                ("FAUCET_PUDGE_SECRETS", "/run/secrets/ckb.json"),
                ("FAUCET_SENDER_POLL_MS", "10000"),
            ]),
        )
        .unwrap();
        assert_eq!(cfg.addr, "127.0.0.1:3999");
        assert!(!cfg.sender_on);
        assert_eq!(cfg.sender.poll_interval, Duration::from_millis(250));
        assert_eq!(cfg.pudge.max_fee_shannons, 500_000);
        assert_eq!(cfg.pudge.secrets_path, PathBuf::from("/run/secrets/ckb.json"));
    }

    #[test]
    fn real_mode_validation_matches_env_and_cli() {
        // Missing dedicated DB is rejected.
        let err = FaucetConfig::from_sources(
            vec!["--real-ckb".into()],
            &env_of(&[("FAUCET_PUDGE_SECRETS", "/run/secrets/ckb.json")]),
        )
        .unwrap_err();
        assert!(err.contains("explicit dedicated --db"));

        // Missing cWBTC wallet file in dual mode is rejected.
        let err = FaucetConfig::from_sources(
            vec![],
            &env_of(&[
                ("FAUCET_DB", "/data/dual.db"),
                ("FAUCET_REAL_CKB", "true"),
                ("FAUCET_REAL_CWBTC", "true"),
                ("FAUCET_PUDGE_SECRETS", "/run/secrets/ckb.json"),
            ]),
        )
        .unwrap_err();
        assert!(err.contains("FAUCET_PUDGE_CWBTC_SECRETS"));

        // cWBTC without CKB real mode is rejected (local-mock builds only;
        // production builds always run real CKB mode).
        #[cfg(feature = "local-mock")]
        {
            let err = FaucetConfig::from_sources(
                vec![],
                &env_of(&[("FAUCET_REAL_CWBTC", "yes")]),
            )
            .unwrap_err();
            assert!(err.contains("requires --real-ckb"));
        }

        // Bad boolean fails closed instead of silently enabling real mode.
        let err = FaucetConfig::from_sources(
            vec![],
            &env_of(&[("FAUCET_REAL_CKB", "ture")]),
        )
        .unwrap_err();
        assert!(err.contains("invalid boolean FAUCET_REAL_CKB"));
    }

    #[cfg(not(feature = "local-mock"))]
    #[test]
    fn ckb_only_intake_only_compose_env_ignores_unused_cwbtc_settings() {
        let cfg = FaucetConfig::from_sources(
            vec![],
            &env_of(&[
                ("FAUCET_DB", "/var/lib/faucet/pudge-dual.db"),
                ("FAUCET_REAL_CKB", "true"),
                ("FAUCET_REAL_CWBTC", "false"),
                ("FAUCET_NO_SENDER", "true"),
                ("FAUCET_PUDGE_SECRETS", "/run/secrets/ckb-hot.json"),
                ("FAUCET_PUDGE_CWBTC_SECRETS", "/run/secrets/cwbtc-hot.json"),
                ("FAUCET_PUDGE_CWBTC_MAX_FEE_CKB", "0.01"),
            ]),
        )
        .expect("compose CKB-only + intake-only env must validate");
        assert!(cfg.real_ckb && !cfg.real_cwbtc && !cfg.sender_on);
    }

    #[test]
    fn trusted_proxy_hops_default_env_cli_and_invalid_values() {
        let config = |raw: &str, args| {
            FaucetConfig::from_sources(args, &env_of(&[
                ("FAUCET_DB", "/tmp/test.db"),
                ("FAUCET_PUDGE_SECRETS", "/run/secrets/test.json"),
                ("FAUCET_TRUSTED_PROXY_HOPS", raw),
            ]))
        };
        assert_eq!(config("", vec![]).unwrap().trusted_proxy_hops, 0);
        assert_eq!(config("2", vec![]).unwrap().trusted_proxy_hops, 2);
        let args = vec!["--trusted-proxy-hops".into(), "0".into()];
        assert_eq!(config("2", args).unwrap().trusted_proxy_hops, 0);
        for bad in ["-1", "two", "256"] {
            assert!(config(bad, vec![]).unwrap_err().contains("TRUSTED_PROXY_HOPS"));
        }
    }

    #[test]
    fn parse_ckb_rejects_malformed_amounts() {
        assert_eq!(parse_ckb("0.01").unwrap(), 1_000_000);
        assert_eq!(parse_ckb("1.12345678").unwrap(), 112_345_678);
        assert!(parse_ckb(".5").is_err());
        assert!(parse_ckb("1.123456789").is_err());
        assert!(parse_ckb("-1").is_err());
    }
}
