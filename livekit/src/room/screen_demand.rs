use std::{collections::HashMap, sync::Arc, time::Duration};

use livekit_protocol as proto;
use parking_lot::Mutex;

use crate::{options::VideoCodec, prelude::*};

type Qualities = [Option<bool>; 3];
const UNKNOWN: Qualities = [None; 3];

/// Match the actual publication codec. Other codecs' disabled layers are
/// not evidence that this sender has no subscribers.
fn qualities(update: &proto::SubscribedQualityUpdate, codec: VideoCodec) -> Qualities {
    #[allow(deprecated)]
    let entries = if update.subscribed_codecs.is_empty() {
        &update.subscribed_qualities
    } else {
        let mut matching = update.subscribed_codecs.iter().filter(|item| {
            let name = item.codec.rsplit('/').next().unwrap_or_default();
            name.eq_ignore_ascii_case(codec.as_str())
        });
        let Some(item) = matching.next() else { return UNKNOWN };
        if matching.next().is_some() {
            return UNKNOWN;
        }
        &item.qualities
    };
    let mut result = UNKNOWN;
    for entry in entries {
        let Some(slot) = result.get_mut(entry.quality as usize) else { return UNKNOWN };
        if slot.replace(entry.enabled).is_some() {
            return UNKNOWN;
        }
    }
    result
}

struct ScreenSender {
    track: LocalVideoTrack,
    codec: VideoCodec,
    demand: Qualities,
    paused: bool,
    dirty: bool,
    retrying: bool,
}

impl ScreenSender {
    fn apply(&mut self) -> Result<(), libwebrtc::RtcError> {
        self.paused = false;
        self.dirty = true;
        self.paused = self.track.set_subscribed_qualities(self.demand)?;
        self.dirty = false;
        self.retrying = false;
        Ok(())
    }
}

#[derive(Default)]
struct State {
    suspended: bool,
    publishing: usize,
    early: HashMap<TrackSid, EarlyUpdate>,
    senders: HashMap<TrackSid, ScreenSender>,
}

struct EarlyUpdate {
    update: proto::SubscribedQualityUpdate,
    subscribed_since: bool,
}

/// Serialize signal delivery with publication and removal. The room's
/// capture loop never waits for a native sender transaction.
#[derive(Default)]
pub(super) struct ScreenDemand {
    state: Mutex<State>,
}

pub(super) struct PendingScreen(Arc<ScreenDemand>);

impl Drop for PendingScreen {
    fn drop(&mut self) {
        let mut state = self.0.state.lock();
        state.publishing -= 1;
        if state.publishing == 0 {
            state.early.clear();
        }
    }
}

impl ScreenDemand {
    pub(super) fn publishing(self: &Arc<Self>) -> PendingScreen {
        self.state.lock().publishing += 1;
        PendingScreen(self.clone())
    }

    pub(super) fn published(
        self: &Arc<Self>,
        sid: TrackSid,
        track: LocalVideoTrack,
        codec: VideoCodec,
    ) {
        let mut state = self.state.lock();
        let demand = state.early.remove(&sid).map_or(UNKNOWN, |early| {
            let demand = qualities(&early.update, codec);
            if early.subscribed_since && !demand.contains(&Some(true)) {
                UNKNOWN
            } else {
                demand
            }
        });
        let mut sender =
            ScreenSender { track, codec, demand, paused: false, dirty: false, retrying: false };
        if demand != UNKNOWN {
            self.apply(&mut sender);
        }
        state.senders.insert(sid, sender);
    }

    pub(super) fn unpublished(&self, sid: &TrackSid) {
        let mut state = self.state.lock();
        state.senders.remove(sid);
        state.early.remove(sid);
    }

    pub(super) fn paused(&self) -> bool {
        self.state.try_lock().is_some_and(|state| {
            !state.suspended
                && state.publishing == 0
                && !state.senders.is_empty()
                && state.senders.values().all(|sender| sender.paused)
        })
    }

    pub(super) fn update(self: &Arc<Self>, update: proto::SubscribedQualityUpdate) {
        let Ok(sid) = TrackSid::try_from(update.track_sid.clone()) else { return };
        let mut state = self.state.lock();
        if state.suspended {
            return;
        }
        if let Some(sender) = state.senders.get_mut(&sid) {
            sender.demand = qualities(&update, sender.codec);
            self.apply(sender);
        } else if state.publishing > 0 && (state.early.len() < 16 || state.early.contains_key(&sid))
        {
            // TrackPublished wakes the publish future independently of room events.
            state.early.insert(sid, EarlyUpdate { update, subscribed_since: false });
        }
    }

    pub(super) fn subscribed(self: &Arc<Self>, sid: &TrackSid) {
        let mut state = self.state.lock();
        if let Some(early) = state.early.get_mut(sid) {
            early.subscribed_since = true;
        }
        if let Some(sender) = state.senders.get_mut(sid) {
            if !sender.demand.contains(&Some(true)) {
                sender.demand = UNKNOWN;
                self.apply(sender);
            }
        }
    }

    pub(super) fn negotiated(self: &Arc<Self>) {
        for sender in self.state.lock().senders.values_mut() {
            if sender.demand != UNKNOWN || sender.dirty {
                self.apply(sender);
            }
        }
    }

    /// A replacement peer connection gets new senders and publication SIDs.
    /// Retire old senders before retries can touch a closed connection.
    pub(super) fn retire(&self) {
        let mut state = self.state.lock();
        state.suspended = true;
        state.early.clear();
        state.senders.clear();
    }

    /// Never transfer an all-off decision across signal connections. A
    /// resume reuses the actual sender, so also undo its native pause.
    pub(super) fn reset(self: &Arc<Self>, suspended: bool) {
        let mut state = self.state.lock();
        state.suspended = suspended;
        state.early.clear();
        for sender in state.senders.values_mut() {
            if sender.demand != UNKNOWN || sender.dirty {
                sender.demand = UNKNOWN;
                self.apply(sender);
            }
        }
    }

    fn apply(self: &Arc<Self>, sender: &mut ScreenSender) {
        if sender.apply().is_ok() || sender.retrying {
            return;
        }
        // A publication can precede its first SDP answer, and renegotiation
        // can invalidate a GetParameters transaction. Always retry the latest
        // demand, never a captured pause that may already have been revoked.
        sender.retrying = true;
        let sid = sender.track.sid();
        let weak = Arc::downgrade(self);
        livekit_runtime::spawn(async move {
            for ms in [100, 500, 2000].into_iter().chain(std::iter::repeat(5000)) {
                livekit_runtime::sleep(Duration::from_millis(ms)).await;
                let Some(control) = weak.upgrade() else { return };
                let mut state = control.state.lock();
                let Some(sender) = state.senders.get_mut(&sid) else { return };
                if !sender.retrying {
                    return;
                }
                match sender.apply() {
                    Ok(()) => return,
                    Err(err) if ms == 2000 => {
                        // A failed resume can leave a previously paused sender
                        // disabled indefinitely: the SFU need not send another
                        // update. Fail open and retry slowly until it is live,
                        // new demand arrives, or this publication is removed.
                        sender.demand = UNKNOWN;
                        log::warn!("restoring all screen layers for {sid}: {err}");
                    }
                    Err(_) => {}
                }
            }
        });
    }
}
