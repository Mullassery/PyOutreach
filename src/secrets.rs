//! Secrets that tenants' settings refer to by name: an email provider's key,
//! or what signs a webhook step. The values are environment variables named
//! `PYOUTREACH_SECRET_<NAME>`, and the operator says whose each one is in
//! `PYOUTREACH_TENANT_SECRETS`. Without that, one tenant could name another's
//! key and have it sent to a server of their own.

use std::collections::{HashMap, HashSet};

use uuid::Uuid;

/// Settings may only name variables with this prefix, so they can never be
/// used to read the server's other secrets.
pub const PREFIX: &str = "PYOUTREACH_SECRET_";
/// `{"<tenant id>": ["<NAME>", ...]}`
pub const TENANTS: &str = "PYOUTREACH_TENANT_SECRETS";

type Assigned = HashMap<Uuid, HashSet<String>>;

fn parse(raw: &str) -> Result<Assigned, String> {
    serde_json::from_str(raw)
        .map_err(|_| format!(r#"{TENANTS} is not valid: it must be like {{"<tenant id>": ["<NAME>"]}}"#))
}

/// The secret called `name`, without the prefix, if it is this tenant's.
pub fn read(tenant: Uuid, name: &str) -> Result<String, String> {
    let assigned = parse(&std::env::var(TENANTS).unwrap_or_else(|_| "{}".into()))?;
    // Said before looking whether it is set, so nobody can probe for names.
    if !assigned.get(&tenant).is_some_and(|names| names.contains(name)) {
        return Err(format!("{PREFIX}{name} is not assigned to this tenant in {TENANTS}"));
    }
    std::env::var(format!("{PREFIX}{name}"))
        .ok()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("the environment variable {PREFIX}{name} is not set on the server"))
}

/// Checked at startup. Fails if there are secrets but nothing says whose they
/// are, and returns the names that belong to nobody.
pub fn check() -> Result<Vec<String>, String> {
    let names = std::env::vars_os().filter_map(|(k, _)| k.to_str()?.strip_prefix(PREFIX).map(String::from));
    unassigned(std::env::var(TENANTS).ok().as_deref(), names.collect())
}

fn unassigned(raw: Option<&str>, mut names: Vec<String>) -> Result<Vec<String>, String> {
    names.sort();
    let Some(raw) = raw else {
        return match names.first() {
            None => Ok(names),
            Some(name) => Err(format!(
                r#"set {TENANTS} to say which tenant may use each {PREFIX}<NAME>, like {{"<tenant id>": ["{name}"]}}"#
            )),
        };
    };
    let assigned = parse(raw)?;
    names.retain(|n| !assigned.values().any(|of| of.contains(n)));
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_finds_secrets_that_are_nobodys() {
        let names = || vec!["MAIL".to_string(), "CRM".to_string()];
        let assigned = format!(r#"{{"{}": ["MAIL"]}}"#, Uuid::new_v4());
        assert_eq!(unassigned(None, vec![]), Ok(vec![]));
        assert!(unassigned(None, names()).unwrap_err().contains("CRM"));
        assert_eq!(unassigned(Some(&assigned), names()), Ok(vec!["CRM".to_string()]));
        for bad in ["", "[]", r#"{"shop": ["MAIL"]}"#] {
            assert!(unassigned(Some(bad), names()).is_err(), "{bad}");
        }
    }
}
