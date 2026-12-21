//! `WHEP_*` flags and environment (M4.md C4). All defaults are safe; secrets are `hide_env_values`.

use super::{IceSettings, RestCredConfig, TlsShims, WhepConfig, WhepWiring};
use anyhow::{bail, Result};
use clap::Args;
use playout_pipeline::monitor::{IcePolicy, MonitorConfig, MonitorHandle, SecretString};
use std::sync::Arc;
use std::time::Duration;

/// Flattened into the `run` subcommand next to `ControlArgs`.
#[derive(Args, Debug, Clone)]
pub struct WhepArgs {
    /// Enable the WHEP confidence monitor.
    #[arg(long, env = "WHEP_ENABLED", default_value_t = true, action = clap::ArgAction::Set)]
    pub whep_enabled: bool,
    /// Maximum concurrent viewers (1..=50).
    #[arg(long, env = "WHEP_MAX_VIEWERS", default_value_t = 4)]
    pub whep_max_viewers: usize,
    /// Monitor video size WxH (even).
    #[arg(long, env = "WHEP_VIDEO_SIZE", default_value = "640x360")]
    pub whep_video_size: String,
    #[arg(long, env = "WHEP_VIDEO_FPS", default_value_t = 15)]
    pub whep_video_fps: u32,
    #[arg(long, env = "WHEP_VIDEO_KBPS", default_value_t = 800)]
    pub whep_video_kbps: u32,
    #[arg(long, env = "WHEP_AUDIO_KBPS", default_value_t = 64)]
    pub whep_audio_kbps: u32,
    #[arg(long, env = "WHEP_KEYINT_S", default_value_t = 2)]
    pub whep_keyint_s: u32,
    /// Allowed CORS origins (comma separated, `*` = any).
    #[arg(
        long,
        env = "WHEP_CORS_ORIGINS",
        value_delimiter = ',',
        default_value = "*"
    )]
    pub whep_cors_origins: Vec<String>,
    /// ICE transport policy: all or relay (relay requires TURN URLs).
    #[arg(long, env = "WHEP_ICE_TRANSPORT_POLICY", default_value = "all")]
    pub whep_ice_transport_policy: String,
    /// `stun:host:port` URLs (comma separated).
    #[arg(long, env = "WHEP_STUN_URLS", value_delimiter = ',')]
    pub whep_stun_urls: Vec<String>,
    /// `turn:`/`turns:` URLs (comma separated), e.g. `turn:h:3478?transport=tcp`, `turns:h:5349?transport=tcp`.
    #[arg(long, env = "WHEP_TURN_URLS", value_delimiter = ',')]
    pub whep_turn_urls: Vec<String>,
    #[arg(long, env = "WHEP_TURN_USERNAME")]
    pub whep_turn_username: Option<String>,
    #[arg(long, env = "WHEP_TURN_CREDENTIAL", hide_env_values = true)]
    pub whep_turn_credential: Option<String>,
    /// TURN REST shared secret (HMAC-SHA1); wins over static credentials.
    #[arg(long, env = "WHEP_TURN_SECRET", hide_env_values = true)]
    pub whep_turn_secret: Option<String>,
    #[arg(long, env = "WHEP_TURN_CRED_TTL_S", default_value_t = 3600)]
    pub whep_turn_cred_ttl_s: u64,
    #[arg(long, env = "WHEP_TURN_USER_LABEL", default_value = "playout")]
    pub whep_turn_user_label: String,
    /// Extra PEM CA for `turns:` (private CA / tests).
    #[arg(long, env = "WHEP_TURN_CA_FILE")]
    pub whep_turn_ca_file: Option<std::path::PathBuf>,
    /// Under relay policy, also use UDP `turn:` URLs for the server's own webrtcbin (needs outbound UDP).
    #[arg(long, env = "WHEP_TURN_ALLOW_UDP", default_value_t = true, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true")]
    pub whep_turn_allow_udp: bool,
    /// SRT address to play the program from, shown on the monitor page (needs the bearer token).
    /// May contain a passphrase.
    #[arg(long, env = "MONITOR_SRT_VIEW_URL", hide_env_values = true)]
    pub monitor_srt_view_url: Option<String>,
    /// Set by [`WhepArgs::default_srt_view_url`] when `monitor_srt_view_url` was derived from the
    /// output address rather than given as `MONITOR_SRT_VIEW_URL`.
    #[arg(skip)]
    pub monitor_srt_view_url_derived: bool,
    /// View-only bearer token for the monitor (`/monitor/status`, `/monitor/stats`, `/whep`).
    /// Never authorises control routes. Grants the SRT view address (and any passphrase).
    #[arg(long, env = "MONITOR_VIEW_TOKEN", hide_env_values = true)]
    pub monitor_view_token: Option<String>,
    #[arg(long, env = "WHEP_CONNECT_TIMEOUT_MS", default_value_t = 20_000)]
    pub whep_connect_timeout_ms: u64,
    #[arg(long, env = "WHEP_GATHER_TIMEOUT_MS", default_value_t = 4_000)]
    pub whep_gather_timeout_ms: u64,
    #[arg(long, env = "WHEP_IDLE_TIMEOUT_MS", default_value_t = 10_000)]
    pub whep_idle_timeout_ms: u64,
}

impl WhepArgs {
    /// Monitor settings for `ProgramConfig::monitor`. Validation errors name the variable, never the value.
    pub fn monitor_config(&self) -> Result<MonitorConfig> {
        let Some((w, h)) = self
            .whep_video_size
            .split_once(['x', 'X'])
            .and_then(|(w, h)| {
                Some((w.trim().parse::<u32>().ok()?, h.trim().parse::<u32>().ok()?))
            })
        else {
            bail!("WHEP_VIDEO_SIZE must be WxH");
        };
        if w == 0 || h == 0 || w % 2 != 0 || h % 2 != 0 {
            bail!("WHEP_VIDEO_SIZE dimensions must be even and > 0");
        }
        if !(1..=50).contains(&self.whep_max_viewers) {
            bail!("WHEP_MAX_VIEWERS must be 1..=50");
        }
        Ok(MonitorConfig {
            enabled: self.whep_enabled,
            video_size: (w, h),
            video_fps: self.whep_video_fps,
            video_kbps: self.whep_video_kbps,
            keyint_s: self.whep_keyint_s,
            audio_kbps: self.whep_audio_kbps,
            max_viewers: self.whep_max_viewers,
            connect_timeout: Duration::from_millis(self.whep_connect_timeout_ms),
            disconnected_timeout: Duration::from_millis(self.whep_idle_timeout_ms),
            gather_timeout: Duration::from_millis(self.whep_gather_timeout_ms),
            ..MonitorConfig::default()
        })
    }

    /// Signalling configuration (Phase 0: parsing and the basic startup checks; the full validation
    /// matrix of M4.md C4 is the whep-engineer's).
    pub fn whep_config(&self) -> Result<WhepConfig> {
        self.whep_config_with(Arc::new(TlsShims::none()))
    }

    /// Starts the `turns:` TLS shims (needs the tokio runtime); fails fast on a bad CA file or URL.
    pub async fn start_shims(&self) -> Result<Arc<TlsShims>> {
        self.whep_config()?; // validate first
        if !self.whep_enabled {
            return Ok(Arc::new(TlsShims::none()));
        }
        let relay = self
            .whep_ice_transport_policy
            .trim()
            .eq_ignore_ascii_case("relay");
        Ok(Arc::new(
            TlsShims::start_with(
                &self.whep_turn_urls,
                self.whep_turn_ca_file.as_deref(),
                relay,
            )
            .await?,
        ))
    }

    pub fn whep_config_with(&self, shims: Arc<TlsShims>) -> Result<WhepConfig> {
        let policy = match self
            .whep_ice_transport_policy
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "all" => IcePolicy::All,
            "relay" => IcePolicy::Relay,
            _ => bail!("WHEP_ICE_TRANSPORT_POLICY must be all or relay"),
        };
        let turn_urls: Vec<String> = self
            .whep_turn_urls
            .iter()
            .filter(|u| !u.trim().is_empty())
            .cloned()
            .collect();
        if policy == IcePolicy::Relay {
            let allow_udp = self.whep_turn_allow_udp;
            let usable = turn_urls
                .iter()
                .any(|u| u.starts_with("turns:") || u.contains("transport=tcp") || allow_udp);
            if !turn_urls.is_empty() && !usable {
                bail!("WHEP_ICE_TRANSPORT_POLICY=relay needs at least one TCP or TLS TURN URL in WHEP_TURN_URLS (UDP is not forwarded while WHEP_TURN_ALLOW_UDP=false; set it to true to use UDP TURN, which needs outbound UDP)");
            }
            let has_udp = turn_urls
                .iter()
                .any(|u| !u.starts_with("turns:") && !u.contains("transport=tcp"));
            if has_udp && !allow_udp {
                tracing::warn!("relay policy: UDP TURN URLs in WHEP_TURN_URLS are ignored by the server (clients still see them); set WHEP_TURN_ALLOW_UDP=true to use them");
            } else if has_udp {
                tracing::info!("relay policy with WHEP_TURN_ALLOW_UDP: server webrtcbin uses UDP TURN (outbound UDP from a host interface required)");
            }
        }
        if policy == IcePolicy::Relay && turn_urls.is_empty() {
            bail!("WHEP_ICE_TRANSPORT_POLICY=relay requires WHEP_TURN_URLS");
        }
        for u in turn_urls.iter().chain(self.whep_stun_urls.iter()) {
            if !valid_ice_url(u) {
                bail!("WHEP_TURN_URLS/WHEP_STUN_URLS contains an unparsable URL");
            }
        }
        let has_static = matches!((&self.whep_turn_username, &self.whep_turn_credential),
            (Some(u), Some(c)) if !u.is_empty() && !c.is_empty());
        let has_rest = self
            .whep_turn_secret
            .as_deref()
            .is_some_and(|s| !s.is_empty());
        if !turn_urls.is_empty() && !has_static && !has_rest {
            bail!("WHEP_TURN_URLS requires credentials (WHEP_TURN_SECRET or WHEP_TURN_USERNAME + WHEP_TURN_CREDENTIAL)");
        }
        if has_static && has_rest {
            tracing::warn!(
                "both WHEP_TURN_SECRET and static TURN credentials are set; the REST secret wins"
            );
        }
        if has_rest && self.whep_turn_cred_ttl_s < 30 {
            bail!("WHEP_TURN_CRED_TTL_S must be at least 30");
        }
        let rest = self
            .whep_turn_secret
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| RestCredConfig {
                secret: SecretString::new(s),
                ttl: Duration::from_secs(self.whep_turn_cred_ttl_s),
                label: self.whep_turn_user_label.clone(),
            });
        let static_cred = match (&self.whep_turn_username, &self.whep_turn_credential) {
            (Some(u), Some(c)) if !u.is_empty() => Some((u.clone(), SecretString::new(c.clone()))),
            _ => None,
        };
        Ok(WhepConfig {
            enabled: self.whep_enabled,
            cors_origins: self.whep_cors_origins.clone(),
            ice: IceSettings {
                policy,
                stun_urls: self.whep_stun_urls.clone(),
                turn_urls,
                static_cred,
                rest,
                tls_ca_file: self.whep_turn_ca_file.clone(),
                allow_udp: self.whep_turn_allow_udp,
            },
            max_body_bytes: 64 * 1024,
            shims,
            srt_view_url: self
                .monitor_srt_view_url
                .as_ref()
                .filter(|u| !u.trim().is_empty())
                .map(|u| SecretString::new(u.clone())),
            srt_view_url_derived: self.monitor_srt_view_url_derived,
            view_token: self
                .monitor_view_token
                .as_deref()
                .filter(|t| !t.is_empty())
                .map(SecretString::new),
        })
    }

    /// Without `MONITOR_SRT_VIEW_URL`, offers the receiving side of an SRT Splice style output
    /// address (`streamid=#!::...,m=publish` becomes `m=request`) on the monitor page.
    pub fn default_srt_view_url(&mut self, srt_uri: &str) {
        if self
            .monitor_srt_view_url
            .as_deref()
            .is_none_or(str::is_empty)
        {
            self.monitor_srt_view_url = derive_srt_view_url(srt_uri);
            self.monitor_srt_view_url_derived = self.monitor_srt_view_url.is_some();
        }
    }

    /// Everything `control::serve` needs; `None` when the monitor is disabled.
    pub fn wiring(
        &self,
        monitor: MonitorHandle,
        shims: Arc<TlsShims>,
    ) -> Result<Option<WhepWiring>> {
        let cfg = self.whep_config_with(shims)?;
        Ok(cfg.enabled.then(|| WhepWiring {
            cfg: Arc::new(cfg),
            monitor,
        }))
    }
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn pct_encode(s: &str) -> String {
    s.bytes()
        .map(|c| match c {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (c as char).to_string()
            }
            _ => format!("%{c:02X}"),
        })
        .collect()
}

/// The receiving side of an SRT Splice output address: same host, port and parameters, with the
/// stream id direction `m=publish` flipped to `m=request`. `None` for other addresses.
pub(crate) fn derive_srt_view_url(srt_uri: &str) -> Option<String> {
    let (base, query) = srt_uri.split_once('?')?;
    let mut found = false;
    let params: Vec<String> = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| match p.split_once('=') {
            Some(("streamid", v)) => {
                let id = pct_decode(v);
                if id.starts_with("#!::") && id.contains("m=publish") {
                    found = true;
                    format!(
                        "streamid={}",
                        pct_encode(&id.replace("m=publish", "m=request"))
                    )
                } else {
                    p.to_string()
                }
            }
            _ => p.to_string(),
        })
        .collect();
    found.then(|| format!("{base}?{}", params.join("&")))
}

/// `stun:`/`turn:`/`turns:` + `host[:port]` + optional `?transport=udp|tcp`.
fn valid_ice_url(u: &str) -> bool {
    let Some((scheme, rest)) = u.split_once(':') else {
        return false;
    };
    if !matches!(scheme, "stun" | "turn" | "turns") {
        return false;
    }
    let (hostport, query) = match rest.split_once('?') {
        Some((h, q)) => (h, Some(q)),
        None => (rest, None),
    };
    if let Some(q) = query {
        if scheme == "stun" || !matches!(q, "transport=udp" | "transport=tcp") {
            return false;
        }
    }
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) if !h.ends_with(']') || h.starts_with('[') => (h, Some(p)),
        _ => (hostport, None),
    };
    !host.is_empty()
        && !host.contains(char::is_whitespace)
        && port.is_none_or(|p| p.parse::<u16>().is_ok())
}

#[cfg(test)]
mod tests {
    use super::{derive_srt_view_url, valid_ice_url, WhepArgs};
    use clap::Parser;

    #[derive(Parser)]
    struct W {
        #[command(flatten)]
        w: WhepArgs,
    }

    fn cfg(extra: &[&str]) -> anyhow::Result<super::WhepConfig> {
        let mut a = vec!["x", "--whep-ice-transport-policy", "relay"];
        a.extend_from_slice(extra);
        W::try_parse_from(a).unwrap().w.whep_config()
    }

    #[test]
    fn relay_udp_only_needs_allow_udp() {
        let base = [
            "--whep-turn-urls",
            "turn:t.test:30034?transport=udp",
            "--whep-turn-username",
            "u",
            "--whep-turn-credential",
            "p",
        ];
        let mut off = base.to_vec();
        off.extend(["--whep-turn-allow-udp", "false"]);
        let e = cfg(&off).unwrap_err().to_string();
        assert!(e.contains("WHEP_TURN_ALLOW_UDP"), "{e}");
        assert!(!e.contains('p') || !e.contains("credential=p"));
        // default on: a UDP-only list works without any flag
        let c = cfg(&base).unwrap();
        assert!(c.ice.allow_udp);
        assert!(W::try_parse_from(["x"]).unwrap().w.whep_turn_allow_udp);
        let mixed = [
            "--whep-turn-urls",
            "turn:t:3478?transport=udp,turn:t:3479?transport=tcp",
            "--whep-turn-secret",
            "s",
        ];
        assert!(cfg(&mixed).unwrap().ice.allow_udp);
        let mut mixed_off = mixed.to_vec();
        mixed_off.extend(["--whep-turn-allow-udp", "false"]);
        assert!(!cfg(&mixed_off).unwrap().ice.allow_udp);
    }

    #[test]
    fn splice_publish_address_maps_to_the_request_side() {
        let u = "srt://h.example:30055?streamid=%23!%3A%3Ar%3Dabc%2Cm%3Dpublish&latency=300";
        assert_eq!(
            derive_srt_view_url(u).as_deref(),
            Some("srt://h.example:30055?streamid=%23%21%3A%3Ar%3Dabc%2Cm%3Drequest&latency=300")
        );
        // plain stream ids and addresses without a stream id are not guessed at
        assert_eq!(derive_srt_view_url("srt://h:1?streamid=plain"), None);
        assert_eq!(derive_srt_view_url("srt://h:1"), None);
        let mut w = W::try_parse_from(["x"]).unwrap().w;
        w.default_srt_view_url(u);
        assert!(w.monitor_srt_view_url.unwrap().contains("m%3Drequest"));
        assert!(w.monitor_srt_view_url_derived);
        let mut set = W::try_parse_from(["x", "--monitor-srt-view-url", "srt://custom:1"])
            .unwrap()
            .w;
        set.default_srt_view_url(u);
        assert_eq!(set.monitor_srt_view_url.as_deref(), Some("srt://custom:1"));
        assert!(!set.monitor_srt_view_url_derived);
    }

    #[test]
    fn relay_without_any_turn_url_still_fails() {
        let e = cfg(&["--whep-turn-allow-udp", "true"]).unwrap_err();
        assert!(e.to_string().contains("WHEP_TURN_URLS"));
    }

    #[test]
    fn url_validation() {
        for ok in [
            "stun:h:3478",
            "turn:h:3478?transport=tcp",
            "turns:h.example:5349?transport=tcp",
            "turn:h",
            "turn:[::1]:3478",
        ] {
            assert!(valid_ice_url(ok), "{ok}");
        }
        for bad in [
            "http://h",
            "turn:",
            "turn:h:port",
            "turn:h?transport=sctp",
            "stun:h?transport=udp",
            "h:3478",
            "turn:h 1:3",
        ] {
            assert!(!valid_ice_url(bad), "{bad}");
        }
    }
}
