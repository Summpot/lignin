//! Go module, workspace and vendor manifests.
use std::collections::BTreeMap;
#[derive(Clone, Debug, Default)]
pub struct GoModInfo {
    pub module_path: Option<String>,
    pub requires: Vec<(String, String)>,
    pub replaces: BTreeMap<String, String>,
}

pub fn parse_go_mod(src: &str) -> GoModInfo {
    let mut info = GoModInfo::default();
    let mut in_require = false;
    let mut in_replace = false;
    for raw in src.lines() {
        let line = raw.split("//").next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line == ")" {
            in_require = false;
            in_replace = false;
            continue;
        }
        if let Some(rest) = line.strip_prefix("module ") {
            info.module_path = Some(rest.trim().to_string());
        } else if line.starts_with("require (") {
            in_require = true;
        } else if line.starts_with("replace (") {
            in_replace = true;
        } else if let Some(rest) = line.strip_prefix("require ") {
            let mut parts = rest.split_whitespace();
            if let (Some(m), Some(v)) = (parts.next(), parts.next()) {
                info.requires.push((m.to_string(), v.to_string()));
            }
        } else if let Some(rest) = line.strip_prefix("replace ") {
            if let Some((lhs, rhs)) = rest.split_once("=>")
                && let Some(m) = lhs.split_whitespace().next()
            {
                info.replaces.insert(m.to_string(), rhs.trim().to_string());
            }
        } else if in_require {
            let mut parts = line.split_whitespace();
            if let (Some(m), Some(v)) = (parts.next(), parts.next()) {
                info.requires.push((m.to_string(), v.to_string()));
            }
        } else if in_replace
            && let Some((lhs, rhs)) = line.split_once("=>")
            && let Some(m) = lhs.split_whitespace().next()
        {
            info.replaces.insert(m.to_string(), rhs.trim().to_string());
        }
    }
    info
}

pub fn parse_go_work(src: &str) -> Vec<String> {
    let mut uses = Vec::new();
    let mut in_use = false;
    for raw in src.lines() {
        let line = raw.split("//").next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line == ")" {
            in_use = false;
            continue;
        }
        if line.starts_with("use (") {
            in_use = true;
        } else if let Some(rest) = line.strip_prefix("use ") {
            uses.push(rest.trim().trim_matches('"').to_string());
        } else if in_use {
            uses.push(line.trim_matches('"').to_string());
        }
    }
    uses
}

pub fn parse_go_vendor_modules(src: &str) -> Vec<String> {
    let mut pkgs = Vec::new();
    for raw in src.lines() {
        let line = raw.trim();
        if !line.is_empty() && !line.starts_with('#') {
            pkgs.push(line.to_string());
        }
    }
    pkgs
}
