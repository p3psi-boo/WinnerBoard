use crate::{Desktop, MAX_SNAPSHOT_SIZE, PROTOCOL_VERSION, Scope, Session, Snapshot};
use serde::{Deserialize, Serialize};
use std::io;

// Full frames remain plain Snapshot JSON. A leading marker makes the two
// schemas unambiguous without wrapping or reserving space in a full frame.
pub const DELTA: u8 = b'+';

#[derive(Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum HostAction {
    Applied {
        applied: u64,
    },
    Annotation {
        #[serde(rename = "annotationReady")]
        id: u32,
    },
    Request(crate::Action),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Delta<S = Session, D = Desktop> {
    pub version: u16,
    pub sequence: u64,
    pub scope: Scope,
    pub session: Option<S>,
    pub desktop: Option<D>,
    pub keep_apps: bool,
    pub keep_notifications: bool,
    pub keep_documents: bool,
}

impl Delta {
    pub fn apply(self, old: &Snapshot) -> Option<Snapshot> {
        if self.version != PROTOCOL_VERSION
            || self.scope != old.scope
            || Some(self.sequence) != next_sequence(Some(old))
        {
            return None;
        }
        let desktop = if let Some(mut desktop) = self.desktop {
            if self.keep_apps {
                if !desktop.apps.is_empty() {
                    return None;
                }
                desktop.apps.clone_from(&old.desktop.apps);
            }
            if self.keep_notifications {
                if !desktop.notifications.is_empty() {
                    return None;
                }
                desktop.notifications.clone_from(&old.desktop.notifications);
            }
            if self.keep_documents {
                if !desktop.documents.is_empty() {
                    return None;
                }
                desktop.documents.clone_from(&old.desktop.documents);
            }
            desktop
        } else {
            if self.keep_apps || self.keep_notifications || self.keep_documents {
                return None;
            }
            old.desktop.clone()
        };
        Some(Snapshot {
            version: self.version,
            sequence: self.sequence,
            reload: false,
            scope: self.scope,
            session: self.session.unwrap_or_else(|| old.session.clone()),
            desktop,
        })
    }
}

pub fn snapshot(
    previous: Option<&Snapshot>,
    reload: bool,
    scope: Scope,
    session: Session,
    desktop: Desktop,
) -> io::Result<Snapshot> {
    Ok(Snapshot {
        version: PROTOCOL_VERSION,
        sequence: next_sequence(previous)
            .ok_or_else(|| io::Error::other("Shell sequence exhausted"))?,
        reload,
        scope,
        session,
        desktop,
    })
}

fn next_sequence(previous: Option<&Snapshot>) -> Option<u64> {
    let last = previous.map_or(0, |old| old.sequence);
    (last < (1 << 53) - 1).then(|| last + 1)
}

pub fn write_json(value: &impl Serialize, buffer: &mut [u8]) -> io::Result<Option<usize>> {
    let limit = buffer.len().min(MAX_SNAPSHOT_SIZE);
    let mut remaining = &mut buffer[..limit];
    match serde_json::to_writer(&mut remaining, value) {
        Ok(()) => Ok(Some(limit - remaining.len())),
        Err(error) if error.io_error_kind() == Some(io::ErrorKind::WriteZero) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub fn encode<'a>(
    previous: Option<&Snapshot>,
    next: &mut Snapshot,
    full: &'a mut [u8],
    delta: &'a mut [u8],
    trim: fn(&mut Snapshot, &mut [u8]) -> io::Result<Option<usize>>,
) -> io::Result<Option<&'a [u8]>> {
    let limit = full.len().min(MAX_SNAPSHOT_SIZE);
    let size = match write_json(next, full)? {
        Some(size) => size,
        None => match trim(next, &mut full[..limit])? {
            Some(size) if size <= limit => size,
            _ => return Ok(None),
        },
    };
    let Some(old) = previous.filter(|old| old.scope == next.scope && !next.reload) else {
        return Ok(Some(&full[..size]));
    };
    let Some((marker, body)) = delta.split_first_mut() else {
        return Ok(Some(&full[..size]));
    };
    *marker = DELTA;
    let budget = body.len().min(size.saturating_sub(2));
    let desktop = &mut next.desktop;
    let changed = *desktop != old.desktop;
    let apps =
        (changed && desktop.apps == old.desktop.apps).then(|| std::mem::take(&mut desktop.apps));
    let notifications = (changed && desktop.notifications == old.desktop.notifications)
        .then(|| std::mem::take(&mut desktop.notifications));
    let documents = (changed && desktop.documents == old.desktop.documents)
        .then(|| std::mem::take(&mut desktop.documents));

    let encoded = write_json(
        &Delta {
            version: next.version,
            sequence: next.sequence,
            scope: next.scope,
            session: (next.session != old.session).then_some(&next.session),
            desktop: changed.then_some(&*desktop),
            keep_apps: apps.is_some(),
            keep_notifications: notifications.is_some(),
            keep_documents: documents.is_some(),
        },
        &mut body[..budget],
    );
    if let Some(apps) = apps {
        desktop.apps = apps;
    }
    if let Some(notifications) = notifications {
        desktop.notifications = notifications;
    }
    if let Some(documents) = documents {
        desktop.documents = documents;
    }

    match encoded? {
        Some(len) => Ok(Some(&delta[..len + 1])),
        None => Ok(Some(&full[..size])),
    }
}

pub fn decode(
    previous: Option<&Snapshot>,
    packet: &mut [u8],
    len: usize,
) -> io::Result<(Snapshot, usize, usize)> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid or out-of-sequence Shell state",
        )
    };
    if len == 0 || len > MAX_SNAPSHOT_SIZE || len > packet.len() {
        return Err(invalid());
    }
    let (snapshot, size) = if packet[0] == DELTA {
        let delta: Delta = serde_json::from_slice(&packet[1..len]).map_err(|_| invalid())?;
        let snapshot = delta
            .apply(previous.ok_or_else(invalid)?)
            .ok_or_else(invalid)?;
        let size = write_json(&snapshot, packet)?.ok_or_else(invalid)?;
        (snapshot, size)
    } else {
        let snapshot: Snapshot = serde_json::from_slice(&packet[..len]).map_err(|_| invalid())?;
        (snapshot, len)
    };
    if snapshot.version != PROTOCOL_VERSION || Some(snapshot.sequence) != next_sequence(previous) {
        return Err(invalid());
    }
    let scope = snapshot.scope;
    let session = &snapshot.session;
    if scope.session != session.id
        || !session
            .seats
            .iter()
            .any(|s| s.id == scope.seat && s.display == scope.display)
    {
        return Err(invalid());
    }
    let Some(display) = session.displays.iter().find(|d| d.id == scope.display) else {
        return Err(invalid());
    };
    let Some(index) = session
        .workspaces
        .iter()
        .position(|w| w.id == display.workspace)
    else {
        return Err(invalid());
    };
    Ok((snapshot, size, index))
}
