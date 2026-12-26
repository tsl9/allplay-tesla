// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/AirPlaySession.kt).

use std::sync::atomic::Ordering;

use cars_core::token;
use cars_plist::dict;

use super::{AirPlaySession, SessionHandle};
use crate::AirPlayInfoPlist;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ClusterContent {
    pub(super) stream: u32,
    pub(super) requested: Option<String>,
    pub(super) displayed: Option<String>,
    pub(super) shown: bool,
    pub(super) token: u64,
}

/// Guarded by the session's cluster content lock; the command lock serializes whole commands around it.
pub(super) struct ClusterState {
    pub(super) content: Option<ClusterContent>,
    setups: u32,
    requested_url: Option<String>,
}

impl ClusterState {
    pub(super) fn new(requested_url: Option<String>) -> Self {
        Self {
            content: None,
            setups: 0,
            requested_url,
        }
    }
}

/// One snapshot of the cluster content: its stream generation, the delivered URL and a route token that
/// changes on every delivery.
pub type ClusterContentRoute = (u32, Option<String>, u64);

impl AirPlaySession {
    /// Asks the iPhone to draw CarPlay's cluster UI on the alt screen (showUI with the display's URL, then a
    /// keyframe) or to stop drawing it (stopUI). The stream stays up either way.
    pub fn set_cluster_ui_shown(&self, shown: bool) -> bool {
        let _command = self.cluster_command.lock();
        if self.closed.load(Ordering::Acquire) || self.cluster_stream() == 0 {
            return false;
        }
        let Some(content) = self.cluster.lock().content.clone() else {
            return false;
        };
        if !shown {
            let sent = self.send_command(&dict! {
                "type" => "stopUI",
                "params" => dict! { "uuid" => AirPlayInfoPlist::ALT_UUID },
            });
            let mut state = self.cluster.lock();
            let Some(current) = state.content.as_mut() else {
                return false;
            };
            if self.closed.load(Ordering::Acquire) || current.stream != content.stream {
                if sent {
                    current.displayed = None;
                    current.shown = false;
                    current.token = token::next();
                }
                return false;
            }
            if sent {
                current.shown = false;
            }
            return sent;
        }
        let Some(requested) = content.requested.clone() else {
            return false;
        };
        self.show_cluster_url(&content, &requested)
    }

    /// Last delivered content for this stream. Pending selections never grant wheel zoom eligibility.
    pub fn cluster_url(&self) -> Option<String> {
        self.cluster_content_route().and_then(|route| route.1)
    }

    pub fn cluster_content_route(&self) -> Option<ClusterContentRoute> {
        let content = self.cluster.lock().content.clone()?;
        if self.closed.load(Ordering::Acquire) || content.stream != self.cluster_stream() {
            return None;
        }
        Some((content.stream, content.displayed, content.token))
    }

    /// Switches the dashboard to another of the iPhone's altScreenURLs without reconnecting. With `send` false
    /// (the map is paused) the URL is only kept for the next showUI. False without a cluster stream.
    pub fn set_cluster_url(&self, url: &str, send: bool) -> bool {
        let _command = self.cluster_command.lock();
        let content = {
            let mut state = self.cluster.lock();
            let cluster_stream = self.cluster_stream();
            let closed = self.closed.load(Ordering::Acquire);
            let has_cluster = self.config.cluster.is_some();
            let Some(current) = state.content.as_mut() else {
                return false;
            };
            if closed || current.stream != cluster_stream || !has_cluster {
                return false;
            }
            current.requested = Some(url.to_owned());
            let content = current.clone();
            state.requested_url = Some(url.to_owned());
            content
        };
        if !send {
            true
        } else {
            self.show_cluster_url(&content, url)
        }
    }

    /// Seeds a retained controller selection even when this phone has not set up its cluster yet.
    pub fn restore_cluster_url(&self, url: &str, send: bool) -> bool {
        let _command = self.cluster_command.lock();
        let content = {
            let mut state = self.cluster.lock();
            if self.closed.load(Ordering::Acquire) || self.config.cluster.is_none() {
                return false;
            }
            state.requested_url = Some(url.to_owned());
            state.content.as_mut().map(|current| {
                current.requested = Some(url.to_owned());
                current.clone()
            })
        };
        match content {
            Some(content) if send && !(content.shown && content.displayed.as_deref() == Some(url)) => {
                self.show_cluster_url(&content, url)
            }
            _ => true,
        }
    }

    fn show_cluster_url(&self, content: &ClusterContent, url: &str) -> bool {
        if self.closed.load(Ordering::Acquire) || self.cluster_stream() != content.stream {
            return false;
        }
        let uuid = AirPlayInfoPlist::ALT_UUID;
        let ui_sent = self.send_command(&dict! {
            "type" => "showUI",
            "params" => dict! { "uuid" => uuid, "url" => url },
        });
        let sent = ui_sent
            && self.cluster_stream() == content.stream
            && !self.closed.load(Ordering::Acquire)
            && self.send_command(&dict! { "type" => "forceKeyFrame", "params" => dict! { "uuid" => uuid } });
        let mut state = self.cluster.lock();
        let cluster_stream = self.cluster_stream();
        let closed = self.closed.load(Ordering::Acquire);
        let Some(current) = state.content.as_mut() else {
            return false;
        };
        if closed || current.stream != content.stream || cluster_stream != content.stream {
            // A command already in flight can outlast re-SETUP; its displayed result is unknown.
            if ui_sent {
                current.displayed = None;
                current.token = token::next();
            }
            return false;
        }
        if ui_sent {
            current.displayed = if sent { Some(url.to_owned()) } else { None };
            current.shown = true;
            current.token = token::next();
        }
        sent
    }

    pub(super) fn begin_cluster_content(&self) {
        let mut state = self.cluster.lock();
        state.setups += 1;
        let stream = state.setups;
        let initial = self
            .config
            .cluster
            .as_ref()
            .and_then(|cluster| cluster.initial_url.clone());
        state.content = Some(ClusterContent {
            stream,
            requested: state.requested_url.clone(),
            displayed: initial,
            shown: true,
            token: token::next(),
        });
        self.cluster_stream.store(stream, Ordering::Release);
    }

    pub(super) fn clear_cluster_content(&self) {
        let mut state = self.cluster.lock();
        self.cluster_stream.store(0, Ordering::Release);
        state.content = None;
    }

    /// Re-SETUP starts at initialURL. The saved live selection is reapplied only after SETUP was answered or the
    /// event channel became ready, without claiming it was displayed before delivery.
    pub(super) fn reapply_cluster_content(&self) {
        let _command = self.cluster_command.lock();
        let Some(content) = self.cluster.lock().content.clone() else {
            return;
        };
        let Some(requested) = content.requested.clone() else {
            return;
        };
        if content.shown && Some(&requested) != content.displayed.as_ref() {
            self.show_cluster_url(&content, &requested);
        }
    }
}
