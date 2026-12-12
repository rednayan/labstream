//! The configuration file.
//!
//! liblsl reads one file at the first call that needs it, keeps the result for
//! the life of the process, and never reads another
//! (`src/api_config.cpp:326-337`). Every port, every multicast group, and
//! every tuning value below comes from that file or from a default.
//!
//! A site that changes `lsl_api.cfg` changes the wire. Two libraries that read
//! the file differently cannot see each other, and no test of the protocol
//! finds that, because both sides are correct on their own defaults.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// A file in the format that liblsl reads.
///
/// The rules come from `src/util/inireader.cpp`:
///
/// * A line that starts with `;` is a comment. **A `#` is not.**
/// * A blank line is skipped.
/// * `[section]` opens a section. The key is then `section.Key`.
/// * A line with no `=` is an error, and one error throws the whole file away.
/// * A repeated key is an error.
/// * The key and the value lose the space around them.
#[derive(Debug, Default, Clone)]
pub struct Ini {
    values: HashMap<String, String>,
}

impl Ini {
    /// Read a file. An error names the line.
    pub fn parse(text: &str) -> Result<Ini, String> {
        let mut values: HashMap<String, String> = HashMap::new();
        let mut section = String::new();
        for (k, raw) in text.lines().enumerate() {
            let line = raw.trim_end_matches('\r');
            let number = k + 1;
            if line.starts_with(';') || line.trim().is_empty() {
                continue;
            }
            if line.starts_with('[') {
                let close = line
                    .find(']')
                    .ok_or_else(|| format!("No closing bracket ] found in line {number}"))?;
                section = format!("{}.", &line[1..close]);
                continue;
            }
            let eq = line
                .find('=')
                .ok_or_else(|| format!("No Key-Value pair in line {number}"))?;
            let key = line[..eq].trim();
            let value = line[eq + 1..].trim();
            if key.is_empty() {
                return Err(format!("Empty key in line {number}"));
            }
            if value.is_empty() {
                return Err(format!("Empty value in line {number}"));
            }
            let full = format!("{section}{key}");
            if values.contains_key(&full) {
                return Err(format!("Duplicate key {full}"));
            }
            values.insert(full, value.to_string());
        }
        Ok(Ini { values })
    }

    /// True when the file explicitly set `key`.
    pub fn contains_key(&self, key: &str) -> bool {
        self.values.contains_key(key)
    }

    /// The text of a key, or a default.
    pub fn text(&self, key: &str, default: &str) -> String {
        self.values
            .get(key)
            .cloned()
            .unwrap_or_else(|| default.to_string())
    }

    /// A whole number, read the way `std::istream` reads one.
    pub fn int(&self, key: &str, default: i64) -> i64 {
        match self.values.get(key) {
            Some(v) => leading_number(v).unwrap_or(0.0) as i64,
            None => default,
        }
    }

    /// A number with a fraction.
    pub fn float(&self, key: &str, default: f64) -> f64 {
        match self.values.get(key) {
            Some(v) => leading_number(v).unwrap_or(0.0),
            None => default,
        }
    }

    /// A yes or no value.
    ///
    /// **Only the text `1` means yes.** `src/util/inireader.hpp` reads a
    /// boolean with `from_string<bool>`, and `src/util/cast.hpp:10` defines
    /// that as `str == "1"`. A file that says `true` therefore means no.
    pub fn flag(&self, key: &str, default: bool) -> bool {
        match self.values.get(key) {
            Some(v) => v == "1",
            None => default,
        }
    }

    /// A set of the form `{a, b, c}`.
    ///
    /// Anything that does not start with `{` and end with `}` is an empty set
    /// (`src/api_config.cpp:40-46`).
    pub fn set(&self, key: &str, default: &str) -> Vec<String> {
        let text = self.text(key, default);
        let t = text.trim();
        if t.len() <= 2 || !t.starts_with('{') || !t.ends_with('}') {
            return Vec::new();
        }
        t[1..t.len() - 1]
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    }
}

/// Read the longest leading run that looks like a number.
fn leading_number(text: &str) -> Option<f64> {
    let b = text.trim_start().as_bytes();
    let mut i = 0;
    if matches!(b.get(i), Some(b'+' | b'-')) {
        i += 1;
    }
    let mut digits = 0usize;
    while matches!(b.get(i), Some(c) if c.is_ascii_digit()) {
        digits += 1;
        i += 1;
    }
    if b.get(i) == Some(&b'.') {
        i += 1;
        while matches!(b.get(i), Some(c) if c.is_ascii_digit()) {
            digits += 1;
            i += 1;
        }
    }
    if digits == 0 {
        return None;
    }
    let mut end = i;
    if matches!(b.get(i), Some(b'e' | b'E')) {
        let mut j = i + 1;
        if matches!(b.get(j), Some(b'+' | b'-')) {
            j += 1;
        }
        let exp_start = j;
        while matches!(b.get(j), Some(c) if c.is_ascii_digit()) {
            j += 1;
        }
        if j > exp_start {
            end = j;
        }
    }
    std::str::from_utf8(&b[..end]).ok()?.parse().ok()
}

/// When fallback discovery runs after multicast finds no stream.
/// `labstream.FallbackDiscovery`. `docs/discovery.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackDiscovery {
    /// Run fallback paths only after wave 1 finds no stream.
    Auto,
    /// Run classic LSL discovery only (multicast, `255.255.255.255`, `KnownPeers` UDP).
    Off,
    /// Run fallback paths on every wave, including wave 1.
    Subnet,
}

impl FallbackDiscovery {
    /// Lowercase name for display and JSON output.
    pub fn as_str(self) -> &'static str {
        match self {
            FallbackDiscovery::Auto => "auto",
            FallbackDiscovery::Off => "off",
            FallbackDiscovery::Subnet => "subnet",
        }
    }

    fn parse(text: &str) -> FallbackDiscovery {
        match text.trim().to_ascii_lowercase().as_str() {
            "off" | "0" | "false" | "none" => FallbackDiscovery::Off,
            "subnet" | "always" | "on" => FallbackDiscovery::Subnet,
            _ => FallbackDiscovery::Auto,
        }
    }
}

/// Every value that changes what travels on the wire.
///
/// The names follow `src/api_config.cpp:168-322`. A value that this
/// implementation does not act on yet is left out rather than read and
/// ignored.
#[derive(Debug, Clone)]
pub struct Config {
    /// The port for a multicast or broadcast query. `ports.MulticastPort`.
    pub multicast_port: u16,
    /// The first port of the unicast range. `ports.BasePort`.
    pub base_port: u16,
    /// How many ports the range holds. `ports.PortRange`.
    pub port_range: u16,
    /// When true, fall back to an operating-system port when every port in the
    /// range is busy. `ports.AllowRandomPorts`.
    pub allow_random_ports: bool,
    /// The session that a stream belongs to. `lab.SessionID`.
    pub session_id: String,
    /// Addresses that a resolver always sends to. `lab.KnownPeers`.
    pub known_peers: Vec<String>,
    /// The groups that a query goes to, for the chosen scope.
    pub multicast_addresses: Vec<String>,
    /// The hop count for a multicast query.
    pub multicast_ttl: u32,
    /// How long a quiet source stays connected. `tuning.WatchdogTimeThreshold`.
    pub watchdog_time_threshold: f64,
    /// How often the clock is measured. `tuning.TimeUpdateInterval`.
    pub time_update_interval: f64,
    /// How many probes an estimate needs. `tuning.TimeUpdateMinProbes`.
    pub time_update_min_probes: u32,
    /// How many probes one burst sends. `tuning.TimeProbeCount`.
    pub time_probe_count: u32,
    /// The gap between two probes. `tuning.TimeProbeInterval`.
    pub time_probe_interval: f64,
    /// How long a burst waits for answers. `tuning.TimeProbeMaxRTT`.
    pub time_probe_max_rtt: f64,
    /// The half-time of the smoothing filter. `tuning.SmoothingHalftime`.
    pub smoothing_halftime: f32,
    /// When true, every pushed timestamp is replaced by the current clock.
    /// `tuning.ForceDefaultTimestamps`.
    pub force_default_timestamps: bool,
    /// The gap between two waves of a background resolver.
    /// `tuning.ContinuousResolveInterval`.
    pub continuous_resolve_interval: f64,
    /// The shortest time a multicast wave waits. `tuning.MulticastMinRTT`.
    pub multicast_min_rtt: f64,
    /// The shortest time a unicast wave waits. `tuning.UnicastMinRTT`.
    pub unicast_min_rtt: f64,
    /// The protocol version that an outlet writes. `tuning.UseProtocolVersion`.
    pub use_protocol_version: i32,
    /// True when an outlet binds an IPv4 stack. `ports.IPv6`.
    pub allow_ipv4: bool,
    /// True when an outlet binds an IPv6 stack. `ports.IPv6`.
    pub allow_ipv6: bool,
    /// The labstream features that this process can use, for example `seq`.
    /// `labstream.Features`. liblsl does not read this key. The value `{}`
    /// turns every feature off. `docs/extensions.md`.
    pub features: Vec<String>,
    /// The time limit of the `resume` history, in seconds.
    /// `labstream.ResumeSeconds`, 30 s by default. The value 0 turns the
    /// history off.
    /// `docs/extensions.md`, section `resume`.
    pub resume_seconds: f64,
    /// The memory limit of the `resume` history, in MiB.
    /// `labstream.ResumeMemory`.
    pub resume_memory_mib: f64,
    /// The disk spool limit of the `resume` history, in MiB.
    /// `labstream.ResumeDisk`, 0 by default (memory only).
    /// `docs/roadmap.md`, step 3.
    pub resume_disk_mib: f64,
    /// Optional directory for disk spool files (`labstream.ResumeDiskPath`).
    /// `None` uses the system temporary directory.
    pub resume_disk_path: Option<String>,
    /// When fallback discovery runs. `labstream.FallbackDiscovery`.
    /// `docs/discovery.md`.
    pub fallback_discovery: FallbackDiscovery,
    /// When true, refuse any feed connection that does not negotiate `enc/1`
    /// (`labstream.RequireEncryption`, off by default, `docs/roadmap.md`, step 14).
    pub require_encryption: bool,
    /// Optional pre-shared key mixed into the `enc/1` key derivation for mutual
    /// peer authentication (`labstream.EncryptionKey`, empty by default).
    pub encryption_key: Option<String>,
    /// Where the values came from, for a report.
    pub source: String,
}

impl Default for Config {
    fn default() -> Config {
        Config::from_ini(&Ini::default(), "the defaults")
    }
}

impl Config {
    /// The limits of the `resume` history from `labstream.ResumeSeconds`,
    /// `labstream.ResumeMemory`, `labstream.ResumeDisk`, and
    /// `labstream.ResumeDiskPath`.
    pub fn history_limits(&self) -> crate::history::HistoryLimits {
        let bytes = self.resume_memory_mib * (1u64 << 20) as f64;
        let disk_bytes = self.resume_disk_mib * (1u64 << 20) as f64;
        crate::history::HistoryLimits {
            seconds: self.resume_seconds,
            bytes: if bytes >= usize::MAX as f64 {
                usize::MAX
            } else {
                bytes as usize
            },
            disk_bytes: if disk_bytes >= u64::MAX as f64 {
                u64::MAX
            } else {
                disk_bytes as u64
            },
            disk_dir: self.resume_disk_path.as_ref().map(std::path::PathBuf::from),
        }
    }

    /// Read a configuration out of a file that was already parsed.
    pub fn from_ini(ini: &Ini, source: &str) -> Config {
        // The scope decides which groups a query reaches, and the hop count.
        // `src/api_config.cpp:211-247`.
        let scope = ini.text("multicast.ResolveScope", "site");
        let rank = |s: &str| match s {
            "machine" => 0,
            "link" => 1,
            "site" => 2,
            "organization" => 3,
            "global" => 4,
            // liblsl throws here, which throws the whole file away.
            _ => 2,
        };
        let level = rank(&scope);
        // Each scope adds an IPv6 group as well, built from one suffix and the
        // prefix of that scope (`src/api_config.cpp:191-247`).
        let v6 = ini.text(
            "multicast.IPv6MulticastGroup",
            "113D:6FDD:2C17:A643:FFE2:1BD1:3CD2",
        );
        let mut addresses = ini.set("multicast.MachineAddresses", "{127.0.0.1}");
        let mut ttl = 0;
        if level >= 1 {
            addresses.extend(ini.set(
                "multicast.LinkAddresses",
                "{255.255.255.255, 224.0.0.1, 224.0.0.183}",
            ));
            addresses.push(format!("FF02:{v6}"));
            ttl = 1;
        }
        if level >= 2 {
            addresses.extend(ini.set("multicast.SiteAddresses", "{239.255.172.215}"));
            addresses.push(format!("FF05:{v6}"));
            ttl = 24;
        }
        if level >= 3 {
            addresses.extend(ini.set("multicast.OrganizationAddresses", "{}"));
            addresses.push(format!("FF08:{v6}"));
            ttl = 32;
        }
        if level >= 4 {
            addresses.extend(ini.set("multicast.GlobalAddresses", "{}"));
            addresses.push(format!("FF0E:{v6}"));
            ttl = 255;
        }
        let ttl_override = ini.int("multicast.TTLOverride", -1);
        if ttl_override >= 0 {
            ttl = ttl_override as u32;
        }
        let address_override = ini.set("multicast.AddressesOverride", "{}");
        if !address_override.is_empty() {
            addresses = address_override;
        }
        // `ports.IPv6` names which stacks an outlet binds
        // (`src/api_config.cpp:172-185`). A word outside the list makes liblsl
        // throw, which throws the whole file away, so the defaults apply.
        let (allow_ipv4, allow_ipv6) = match ini.text("ports.IPv6", "allow").as_str() {
            "disabled" | "disable" => (true, false),
            "forced" | "force" => (false, true),
            _ => (true, true),
        };
        addresses.retain(|a| match a.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V4(_)) => allow_ipv4,
            Ok(std::net::IpAddr::V6(_)) => allow_ipv6,
            Err(_) => false,
        });

        let resume_disk_mib = ini.float("labstream.ResumeDisk", 0.0).max(0.0);
        let resume_disk_path_raw = ini.text("labstream.ResumeDiskPath", "");
        let resume_disk_path = if resume_disk_path_raw.is_empty() {
            None
        } else {
            Some(resume_disk_path_raw)
        };
        // When disk spooling is enabled and `ResumeSeconds` is not explicitly
        // set, let `ResumeDisk` bound retention instead of cutting off at the
        // 30 s RAM default.
        let resume_seconds =
            if resume_disk_mib > 0.0 && !ini.contains_key("labstream.ResumeSeconds") {
                f64::INFINITY
            } else {
                ini.float("labstream.ResumeSeconds", 30.0).max(0.0)
            };

        let encryption_key_raw = ini.text("labstream.EncryptionKey", "");
        let encryption_key = if encryption_key_raw.is_empty() {
            None
        } else {
            Some(encryption_key_raw)
        };
        let require_encryption = ini.flag("labstream.RequireEncryption", false);

        Config {
            multicast_port: ini.int("ports.MulticastPort", 16571) as u16,
            base_port: ini.int("ports.BasePort", 16572) as u16,
            port_range: ini.int("ports.PortRange", 32) as u16,
            allow_random_ports: ini.flag("ports.AllowRandomPorts", true),
            session_id: ini.text("lab.SessionID", "default"),
            known_peers: ini.set("lab.KnownPeers", "{}"),
            features: ini.set(
                "labstream.Features",
                "{seq, resume, dgram, select, shm, comp, meta}",
            ),
            resume_seconds,
            resume_memory_mib: ini.float("labstream.ResumeMemory", 64.0).max(0.0),
            resume_disk_mib,
            resume_disk_path,
            fallback_discovery: FallbackDiscovery::parse(
                &ini.text("labstream.FallbackDiscovery", "auto"),
            ),
            require_encryption,
            encryption_key,
            multicast_addresses: addresses,
            multicast_ttl: ttl,
            watchdog_time_threshold: ini.float("tuning.WatchdogTimeThreshold", 15.0),
            time_update_interval: ini.float("tuning.TimeUpdateInterval", 2.0),
            time_update_min_probes: ini.int("tuning.TimeUpdateMinProbes", 6) as u32,
            time_probe_count: ini.int("tuning.TimeProbeCount", 8) as u32,
            time_probe_interval: ini.float("tuning.TimeProbeInterval", 0.064),
            time_probe_max_rtt: ini.float("tuning.TimeProbeMaxRTT", 0.128),
            smoothing_halftime: ini.float("tuning.SmoothingHalftime", 90.0) as f32,
            force_default_timestamps: ini.flag("tuning.ForceDefaultTimestamps", false),
            continuous_resolve_interval: ini.float("tuning.ContinuousResolveInterval", 0.5),
            multicast_min_rtt: ini.float("tuning.MulticastMinRTT", 0.5),
            unicast_min_rtt: ini.float("tuning.UnicastMinRTT", 0.75),
            use_protocol_version: (ini.int("tuning.UseProtocolVersion", 110) as i32).min(110),
            allow_ipv4,
            allow_ipv6,
            source: source.to_string(),
        }
    }
}

/// Iterate `count` ports starting at `base` without overflowing `u16`.
pub(crate) fn port_range_iter(base: u16, count: u16) -> impl Iterator<Item = u16> {
    let start = u32::from(base);
    let end = (start + u32::from(count)).min(65_536);
    (start..end).map(|p| p as u16)
}

/// A file name that an application set before the first use.
static FILENAME: Mutex<Option<String>> = Mutex::new(None);
/// Text that an application set before the first use.
static CONTENT: Mutex<Option<String>> = Mutex::new(None);
static LOADED: OnceLock<Config> = OnceLock::new();

/// Name the file to read. Call this before anything else.
///
/// `lsl_set_config_filename`. A call after the configuration is read has no
/// effect, on either implementation.
pub fn set_filename(path: &str) {
    *FILENAME.lock().unwrap() = Some(path.to_string());
}

/// Give the configuration as text. Call this before anything else.
///
/// `lsl_set_config_content`. liblsl uses the text once and then drops it
/// (`src/api_config.cpp:57-70`).
pub fn set_content(text: &str) {
    *CONTENT.lock().unwrap() = Some(text.to_string());
}

/// The configuration of this process.
///
/// The file is read once. Every later call returns the same values, which is
/// what liblsl does with `std::call_once` (`src/api_config.cpp:326`).
pub fn get() -> &'static Config {
    LOADED.get_or_init(load)
}

/// Where liblsl looks, in order. `src/api_config.cpp:70-110`.
fn candidates() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(name) = FILENAME.lock().unwrap().clone() {
        if std::fs::File::open(&name).is_ok() {
            out.push(name);
        }
    }
    // The environment takes precedence over the name that an application set.
    if let Ok(env) = std::env::var("LSLAPICFG") {
        if std::fs::File::open(&env).is_ok() {
            out.insert(0, env);
        }
    }
    out.push("lsl_api.cfg".to_string());
    if let Ok(home) = std::env::var("HOME") {
        out.push(format!("{home}/lsl_api/lsl_api.cfg"));
    }
    out.push("/etc/lsl_api/lsl_api.cfg".to_string());
    out
}

fn load() -> Config {
    if let Some(text) = CONTENT.lock().unwrap().take() {
        match Ini::parse(&text) {
            Ok(ini) => return Config::from_ini(&ini, "the text that the application gave"),
            // A file that does not parse leaves the defaults in place.
            Err(_) => return Config::default(),
        }
    }
    for name in candidates() {
        if let Ok(text) = std::fs::read_to_string(&name) {
            return match Ini::parse(&text) {
                Ok(ini) => Config::from_ini(&ini, &name),
                Err(_) => Config::default(),
            };
        }
    }
    Config::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_section_becomes_part_of_the_key() {
        let ini = Ini::parse("[ports]\nBasePort = 17000\n").expect("a file");
        assert_eq!(ini.int("ports.BasePort", 16572), 17000);
        assert_eq!(ini.int("BasePort", 16572), 16572);
    }

    #[test]
    fn only_a_semicolon_starts_a_comment() {
        // `src/util/inireader.cpp:13` tests for `;` and nothing else. A `#`
        // makes the line a key with no `=`, which throws the file away.
        assert!(Ini::parse("; a note\n[lab]\nSessionID = x\n").is_ok());
        assert!(Ini::parse("# a note\n[lab]\nSessionID = x\n").is_err());
    }

    #[test]
    fn only_the_digit_one_means_yes() {
        // `src/util/cast.hpp:10` defines this as `str == "1"`.
        let ini = Ini::parse("[tuning]\nA = 1\nB = true\nC = 0\n").expect("a file");
        assert!(ini.flag("tuning.A", false));
        assert!(!ini.flag("tuning.B", false));
        assert!(!ini.flag("tuning.C", true));
        assert!(ini.flag("tuning.Missing", true));
    }

    #[test]
    fn a_repeated_key_throws_the_file_away() {
        assert!(Ini::parse("[lab]\nSessionID = a\nSessionID = b\n").is_err());
    }

    #[test]
    fn a_line_with_no_equals_sign_throws_the_file_away() {
        assert!(Ini::parse("[lab]\nSessionID\n").is_err());
    }

    #[test]
    fn a_set_needs_both_braces() {
        let ini = Ini::parse("[lab]\nA = {x, y}\nB = x, y\nC = {}\n").expect("a file");
        assert_eq!(ini.set("lab.A", "{}"), vec!["x", "y"]);
        assert!(ini.set("lab.B", "{}").is_empty());
        assert!(ini.set("lab.C", "{}").is_empty());
    }

    #[test]
    fn the_space_around_a_key_and_a_value_is_dropped() {
        let ini = Ini::parse("[lab]\n   SessionID   =   my lab   \n").expect("a file");
        assert_eq!(ini.text("lab.SessionID", ""), "my lab");
    }

    #[test]
    fn the_defaults_match_the_values_in_the_source() {
        let c = Config::default();
        assert_eq!(c.multicast_port, 16571);
        assert_eq!(c.base_port, 16572);
        assert_eq!(c.port_range, 32);
        assert_eq!(c.session_id, "default");
        assert_eq!(c.watchdog_time_threshold, 15.0);
        assert_eq!(c.time_update_interval, 2.0);
        assert_eq!(c.time_update_min_probes, 6);
        assert_eq!(c.time_probe_count, 8);
        assert_eq!(c.time_probe_interval, 0.064);
        assert_eq!(c.time_probe_max_rtt, 0.128);
        assert_eq!(c.smoothing_halftime, 90.0);
        assert!(!c.force_default_timestamps);
        assert_eq!(c.use_protocol_version, 110);
    }

    #[test]
    fn the_resume_limits_have_defaults_and_a_file_sets_them() {
        let c = Config::from_ini(&Ini::default(), "test");
        assert_eq!(c.history_limits(), crate::history::HistoryLimits::DEFAULT);
        let set =
            Ini::parse("[labstream]\nResumeSeconds = 2.5\nResumeMemory = 1\n").expect("a file");
        let limits = Config::from_ini(&set, "test").history_limits();
        assert_eq!(limits.seconds, 2.5);
        assert_eq!(limits.bytes, 1 << 20);
        let off = Ini::parse("[labstream]\nResumeSeconds = 0\n").expect("a file");
        assert!(!Config::from_ini(&off, "test")
            .history_limits()
            .allow_history());
        let negative = Ini::parse("[labstream]\nResumeMemory = -5\n").expect("a file");
        assert!(!Config::from_ini(&negative, "test")
            .history_limits()
            .allow_history());
        let disk = Ini::parse("[labstream]\nResumeDisk = 512\nResumeDiskPath = /tmp/spool\n")
            .expect("a file");
        let dlimits = Config::from_ini(&disk, "test").history_limits();
        assert_eq!(dlimits.disk_bytes, 512 << 20);
        assert_eq!(
            dlimits.disk_dir.as_deref(),
            Some(std::path::Path::new("/tmp/spool"))
        );
        assert!(dlimits.seconds.is_infinite());
    }

    #[test]
    fn the_labstream_features_are_on_by_default_and_a_file_turns_them_off() {
        let c = Config::from_ini(&Ini::default(), "test");
        assert_eq!(
            c.features,
            vec![
                "seq".to_string(),
                "resume".to_string(),
                "dgram".to_string(),
                "select".to_string(),
                "shm".to_string(),
                "comp".to_string(),
                "meta".to_string()
            ]
        );
        let off = Ini::parse("[labstream]\nFeatures = {}\n").expect("a file");
        assert!(Config::from_ini(&off, "test").features.is_empty());
    }

    #[test]
    fn the_scope_decides_the_groups_and_the_hop_count() {
        let of = |scope: &str| {
            let ini =
                Ini::parse(&format!("[multicast]\nResolveScope = {scope}\n")).expect("a file");
            Config::from_ini(&ini, "test")
        };
        let machine = of("machine");
        assert_eq!(machine.multicast_addresses, vec!["127.0.0.1"]);
        assert_eq!(machine.multicast_ttl, 0);

        let link = of("link");
        assert!(link
            .multicast_addresses
            .contains(&"224.0.0.183".to_string()));
        assert!(!link
            .multicast_addresses
            .contains(&"239.255.172.215".to_string()));
        assert_eq!(link.multicast_ttl, 1);

        let site = of("site");
        assert!(site
            .multicast_addresses
            .contains(&"239.255.172.215".to_string()));
        assert_eq!(site.multicast_ttl, 24);
    }

    #[test]
    fn an_address_override_replaces_the_whole_list() {
        let ini =
            Ini::parse("[multicast]\nAddressesOverride = {10.0.0.1, 10.0.0.2}\n").expect("a file");
        let c = Config::from_ini(&ini, "test");
        assert_eq!(c.multicast_addresses, vec!["10.0.0.1", "10.0.0.2"]);
    }

    #[test]
    fn a_hop_count_override_wins() {
        let ini = Ini::parse("[multicast]\nTTLOverride = 7\n").expect("a file");
        assert_eq!(Config::from_ini(&ini, "test").multicast_ttl, 7);
    }

    #[test]
    fn the_protocol_version_never_rises_above_the_one_this_library_speaks() {
        let ini = Ini::parse("[tuning]\nUseProtocolVersion = 200\n").expect("a file");
        assert_eq!(Config::from_ini(&ini, "test").use_protocol_version, 110);
        let ini = Ini::parse("[tuning]\nUseProtocolVersion = 100\n").expect("a file");
        assert_eq!(Config::from_ini(&ini, "test").use_protocol_version, 100);
    }

    #[test]
    fn fallback_discovery_defaults_to_auto_and_parses_modes() {
        let def = Config::default();
        assert_eq!(def.fallback_discovery, FallbackDiscovery::Auto);
        let off = Ini::parse("[labstream]\nFallbackDiscovery = off\n").expect("a file");
        assert_eq!(
            Config::from_ini(&off, "test").fallback_discovery,
            FallbackDiscovery::Off
        );
        let sub = Ini::parse("[labstream]\nFallbackDiscovery = subnet\n").expect("a file");
        assert_eq!(
            Config::from_ini(&sub, "test").fallback_discovery,
            FallbackDiscovery::Subnet
        );
    }

    #[test]
    fn port_range_iter_avoids_u16_overflow_and_allow_random_ports_parses() {
        let ports: Vec<u16> = port_range_iter(65_530, 32).collect();
        assert_eq!(ports, vec![65_530, 65_531, 65_532, 65_533, 65_534, 65_535]);
        assert!(port_range_iter(16_572, 0).next().is_none());

        assert!(Config::default().allow_random_ports);
        let off = Ini::parse("[ports]\nAllowRandomPorts = 0\n").expect("a file");
        assert!(!Config::from_ini(&off, "test").allow_random_ports);
        let on = Ini::parse("[ports]\nAllowRandomPorts = 1\n").expect("a file");
        assert!(Config::from_ini(&on, "test").allow_random_ports);
    }

    #[test]
    fn signed_scientific_notation_parses_in_config() {
        let ini = Ini::parse("[tuning]\nTimeProbeInterval = 1e-3\nTimeProbeMaxRTT = 1.5e+02\n")
            .expect("a file");
        let c = Config::from_ini(&ini, "test");
        assert!((c.time_probe_interval - 1e-3).abs() < 1e-12);
        assert!((c.time_probe_max_rtt - 150.0).abs() < 1e-12);
        assert!((leading_number("-2.5E-04").unwrap() + 2.5e-4).abs() < 1e-12);
        assert!((leading_number("100echo").unwrap() - 100.0).abs() < 1e-12);
    }
}
