//! Use the same namespace and UUID tie-breakers as the replay destination picker.
use sift_core::config::NamespaceProfile;
use uuid::Uuid;

use crate::state::Connection;

fn label<'a>(
    (id, name, service): (Uuid, &str, &str),
    peers: impl Iterator<Item = (Uuid, &'a str, &'a str)>,
    breadcrumb: bool,
) -> String {
    let mut duplicate = false;
    let mut needs_id = false;
    for (other, other_name, other_service) in peers {
        if id != other && name.trim().eq_ignore_ascii_case(other_name.trim()) {
            duplicate = true;
            needs_id |= service.trim().eq_ignore_ascii_case(other_service.trim());
        }
    }
    let mut text = if breadcrumb {
        format!("{name} › {service}")
    } else if duplicate && !service.is_empty() {
        format!("{name} ({service})")
    } else {
        name.to_owned()
    };
    if needs_id {
        use std::fmt::Write as _;
        let _ = write!(text, " [{id}]");
    }
    text
}

fn live_identity(connection: &Connection) -> (Uuid, &str, &str) {
    (
        connection.profile_id,
        &connection.name,
        connection
            .info
            .as_ref()
            .map_or("", |info| info.name.as_str()),
    )
}

pub(super) fn live(connection: &Connection, all: &[Connection], breadcrumb: bool) -> String {
    label(
        live_identity(connection),
        all.iter().map(live_identity),
        breadcrumb,
    )
}

fn saved_identity(profile: &NamespaceProfile) -> (Uuid, &str, &str) {
    let host = profile
        .endpoint
        .as_ref()
        .and_then(|url| url.host_str())
        .unwrap_or_default();
    (profile.id, &profile.name, host)
}

pub(super) fn saved(profile: &NamespaceProfile, all: &[NamespaceProfile]) -> String {
    label(
        saved_identity(profile),
        all.iter().map(saved_identity),
        false,
    )
}
