//! Updates the rule-sets clients download as `type: remote`, from
//! /usr/share/nginx/sing-box-client-rulesets/rulesets, served by the
//! loopback-only nginx block. The updater owns that root directory:
//!
//! ```text
//! <root>/rulesets/  finished .srs files only (dir 0755, files 0644)
//! <root>/staging/   downloads, JSON sources and .srs.tmp (dir 0700)
//! ```
//!
//! The final step renames `staging/<name>.srs.tmp` to `rulesets/<name>.srs`. That
//! rename is only atomic within one mount, so both subdirectories live under a
//! single root, which is a single `ReadWritePaths=` entry in the service.

use retry::delay::Exponential;
use retry::retry;
use serde::Serialize;
use std::collections::BTreeSet;
use std::fs;
use std::io::copy;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, exit};
use std::time::Duration;
use ureq::Agent;
use ureq::tls::{TlsConfig, TlsProvider};

fn main() {
    const ROOT: &str = "/usr/share/nginx/sing-box-client-rulesets";
    const SINGBOX: &str = "/usr/local/bin/sing-box";
    const RETRIES: usize = 5;
    let updater = Updater::new(ROOT.into(), SINGBOX.into(), RETRIES);
    const JOBS: &[Job] = &[
        Job {
            name: "private",
            url: "https://raw.githubusercontent.com/Loyalsoldier/surge-rules/release/private.txt",
            kind: Kind::Domain,
        },
        Job {
            name: "direct-expanded",
            url: "https://raw.githubusercontent.com/Loyalsoldier/surge-rules/release/direct.txt",
            kind: Kind::Domain,
        },
        Job {
            name: "direct-strict",
            url: "https://raw.githubusercontent.com/felixonmars/dnsmasq-china-list/master/accelerated-domains.china.conf",
            kind: Kind::Dnsmasq,
        },
        Job {
            name: "proxy-expanded",
            url: "https://raw.githubusercontent.com/Loyalsoldier/surge-rules/release/proxy.txt",
            kind: Kind::Domain,
        },
        Job {
            name: "tld-not-cn",
            url: "https://raw.githubusercontent.com/Loyalsoldier/surge-rules/release/tld-not-cn.txt",
            kind: Kind::Domain,
        },
        Job {
            name: "cncidr-v4",
            url: "https://raw.githubusercontent.com/Loyalsoldier/surge-rules/release/cncidr.txt",
            kind: Kind::Cidr4,
        },
    ];
    if !updater.run(JOBS).is_empty() {
        exit(1);
    }
}

#[derive(Clone, Copy)]
enum Kind {
    /// Surge domain list: `.example.com` is a suffix, anything else an exact domain.
    Domain,
    /// dnsmasq `server=/example.com/...` lines, each one a domain suffix.
    Dnsmasq,
    /// Surge `IP-CIDR` lines.
    Cidr4,
}

struct Job {
    name: &'static str,
    url: &'static str,
    kind: Kind,
}

#[derive(Serialize)]
struct RuleSet {
    version: u8,
    rules: Vec<Rule>,
}

#[derive(Serialize, Default)]
struct Rule {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    ip_cidr: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    domain: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    domain_suffix: Vec<String>,
}

fn dump_trash(trash: &[PathBuf]) {
    for file in trash {
        let _ = fs::remove_file(file);
    }
}

struct Updater {
    agent: Agent,
    rulesets: PathBuf,
    staging: PathBuf,
    singbox: PathBuf,
    retries: usize,
}

impl Updater {
    fn new(root: PathBuf, singbox: PathBuf, retries: usize) -> Self {
        let agent = Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_mins(1)))
            .tls_config(
                TlsConfig::builder()
                    .provider(TlsProvider::NativeTls)
                    .build(),
            )
            .build()
            .into();
        Self {
            agent,
            rulesets: root.join("rulesets"),
            staging: root.join("staging"),
            singbox,
            retries,
        }
    }

    /// Updates each job's `rulesets/<name>.srs`, returning the names of the jobs that failed.
    fn run(&self, jobs: &[Job]) -> Vec<&'static str> {
        if let Err(msg) = self.prepare() {
            eprintln!("{msg}");
            return jobs.iter().map(|job| job.name).collect();
        }
        let mut failed = Vec::new();
        for job in jobs {
            let mut trash = Vec::new();
            let result = self.update(job, &mut trash);
            dump_trash(&trash);
            match result {
                Ok(count) => println!("{}.srs updated ({count} entries)", job.name),
                Err(msg) => {
                    eprintln!("{}: {msg}", job.name);
                    failed.push(job.name);
                }
            }
        }
        failed
    }

    /// Creates `rulesets/` and `staging/` if missing and enforces their modes on
    /// every run, so `staging/` is never readable by nginx.
    fn prepare(&self) -> Result<(), String> {
        for (dir, mode) in [(&self.rulesets, 0o755), (&self.staging, 0o700)] {
            fs::create_dir_all(dir)
                .and_then(|()| fs::set_permissions(dir, fs::Permissions::from_mode(mode)))
                .map_err(|e| format!("failed to prepare {}: {e}", dir.display()))?;
        }
        Ok(())
    }

    fn update(&self, job: &Job, trash: &mut Vec<PathBuf>) -> Result<usize, String> {
        let name = job.name;
        let txt = self.staging.join(format!("{name}.txt"));
        trash.push(txt.clone());
        let backoff = Exponential::from_millis(2000).take(self.retries);
        retry(backoff, || {
            let response = self.agent.get(job.url).call()?;
            let mut file = fs::File::create(&txt)?;
            copy(&mut response.into_body().into_reader(), &mut file)?;
            Ok::<(), Box<dyn std::error::Error>>(())
        })
        .map_err(|_| format!("download failed after retries; keeping existing {name}.srs"))?;
        let raw = fs::read_to_string(&txt).map_err(|e| format!("read: {e}"))?;
        let (rule, count) = build(&raw, job.kind).ok_or_else(|| {
            format!("parsed 0 entries (bad download); keeping existing {name}.srs")
        })?;
        let ruleset = RuleSet {
            version: 5,
            rules: vec![rule],
        };
        let doc = serde_json::to_string(&ruleset)
            .map_err(|e| format!("failed to serialize JSON: {e}"))?;
        let json = self.staging.join(format!("{name}.json"));
        trash.push(json.clone());
        fs::write(&json, doc).map_err(|e| format!("write json: {e}"))?;
        let tmp = self.staging.join(format!("{name}.srs.tmp"));
        trash.push(tmp.clone());
        let ok = Command::new(&self.singbox)
            .arg("rule-set")
            .arg("compile")
            .arg("--output")
            .arg(&tmp)
            .arg(&json)
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            return Err(format!("compile failed; keeping existing {name}.srs"));
        }
        self.install(&tmp, &self.rulesets.join(format!("{name}.srs")))?;
        Ok(count)
    }

    /// Moves a compiled `.srs` from `staging/` into `rulesets/`: world-readable
    /// (nginx runs as a different user), flushed to disk before it becomes
    /// visible, swapped in atomically, then the swap itself flushed.
    fn install(&self, tmp: &Path, srs: &Path) -> Result<(), String> {
        fs::set_permissions(tmp, fs::Permissions::from_mode(0o644))
            .map_err(|e| format!("chmod: {e}"))?;
        fs::File::open(tmp)
            .and_then(|f| f.sync_all())
            .map_err(|e| format!("fsync: {e}"))?;
        fs::rename(tmp, srs).map_err(|e| format!("rename: {e}"))?;
        fs::File::open(&self.rulesets)
            .and_then(|d| d.sync_all())
            .map_err(|e| format!("fsync {}: {e}", self.rulesets.display()))?;
        Ok(())
    }
}

fn build(raw: &str, kind: Kind) -> Option<(Rule, usize)> {
    match kind {
        Kind::Domain => build_domain(raw),
        Kind::Dnsmasq => build_dnsmasq(raw),
        Kind::Cidr4 => build_cidr4(raw),
    }
}

fn build_cidr4(raw: &str) -> Option<(Rule, usize)> {
    let mut rule = Rule::default();
    let mut cidrs: BTreeSet<String> = BTreeSet::new();
    for line in raw.lines() {
        let Some(rest) = line.trim().strip_prefix("IP-CIDR,") else {
            continue;
        };
        let cidr = rest.split(',').next().unwrap_or("").trim();
        if !cidr.is_empty() {
            cidrs.insert(cidr.to_string());
        }
    }
    if cidrs.is_empty() {
        return None;
    }
    let count = cidrs.len();
    rule.ip_cidr = cidrs.into_iter().collect();
    Some((rule, count))
}

fn build_domain(raw: &str) -> Option<(Rule, usize)> {
    let mut rule = Rule::default();
    let mut domain: BTreeSet<String> = BTreeSet::new();
    let mut suffix: BTreeSet<String> = BTreeSet::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('.') {
            suffix.insert(rest.to_string());
        } else {
            domain.insert(line.to_string());
        }
    }
    let count = domain.len() + suffix.len();
    if count == 0 {
        return None;
    }
    rule.domain = domain.into_iter().collect();
    rule.domain_suffix = suffix.into_iter().collect();
    Some((rule, count))
}

fn build_dnsmasq(raw: &str) -> Option<(Rule, usize)> {
    let mut rule = Rule::default();
    let mut suffix: BTreeSet<String> = BTreeSet::new();
    for line in raw.lines() {
        let Some(rest) = line.trim().strip_prefix("server=/") else {
            continue;
        };
        let Some(domain) = rest.split('/').next() else {
            continue;
        };
        let domain = domain.trim();
        if !domain.is_empty() {
            suffix.insert(domain.to_string());
        }
    }
    let count = suffix.len();
    if count == 0 {
        return None;
    }
    rule.domain_suffix = suffix.into_iter().collect();
    Some((rule, count))
}
