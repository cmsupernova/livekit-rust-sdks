// Copyright 2025 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

// Keep a registration alive exactly as long as its caller, including during
// the signal write. External cancellation drops the future at either await.
use std::{collections::HashMap, hash::Hash, sync::Arc};

use parking_lot::Mutex;
use tokio::sync::oneshot;

pub(super) struct Pending<K, T> {
    entries: Mutex<HashMap<K, (Arc<()>, oneshot::Sender<T>)>>,
}

impl<K, T> Default for Pending<K, T> {
    fn default() -> Self {
        Self { entries: Mutex::new(HashMap::new()) }
    }
}

struct Registration<'a, K: Eq + Hash, T> {
    pending: &'a Pending<K, T>,
    key: K,
    ticket: Arc<()>,
}

impl<K: Eq + Hash, T> Drop for Registration<'_, K, T> {
    fn drop(&mut self) {
        let mut entries = self.pending.entries.lock();
        // A reply may have removed us and a new publish reused the CID.
        if entries.get(&self.key).is_some_and(|(id, _)| Arc::ptr_eq(id, &self.ticket)) {
            entries.remove(&self.key);
        }
    }
}

impl<K: Eq + Hash + Clone, T> Pending<K, T> {
    pub(super) async fn request(
        &self,
        key: K,
        send: impl std::future::Future<Output = ()>,
    ) -> Result<T, &'static str> {
        let ticket = Arc::new(());
        let (tx, rx) = oneshot::channel();
        {
            let mut entries = self.entries.lock();
            if entries.contains_key(&key) {
                return Err("request already pending");
            }
            entries.insert(key.clone(), (ticket.clone(), tx));
        }
        let _registration = Registration { pending: self, key, ticket };
        send.await;
        rx.await.map_err(|_| "request cancelled")
    }

    pub(super) fn remove(&self, key: &K) -> Option<oneshot::Sender<T>> {
        self.entries.lock().remove(key).map(|(_, tx)| tx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::{pending, Future},
        task::{Context, Waker},
    };

    #[test]
    fn cancellation_during_send_or_reply_releases_key() {
        let requests = Pending::<u32, u32>::default();
        let mut cx = Context::from_waker(Waker::noop());
        for during_write in [true, false] {
            let mut first = Box::pin(requests.request(1, async {
                if during_write {
                    pending::<()>().await
                }
            }));
            assert!(first.as_mut().poll(&mut cx).is_pending());
            let mut duplicate = Box::pin(requests.request(1, async { panic!() }));
            assert!(matches!(duplicate.as_mut().poll(&mut cx), std::task::Poll::Ready(Err(_))));
            drop(first);
            assert!(requests.remove(&1).is_none());
        }
    }

    #[test]
    fn early_response_and_reused_key_do_not_lose_waiter() {
        let requests = Pending::default();
        let mut cx = Context::from_waker(Waker::noop());
        let mut first = Box::pin(requests.request(1, async {
            requests.remove(&1).unwrap().send(5).unwrap();
            pending::<()>().await;
        }));
        assert!(first.as_mut().poll(&mut cx).is_pending());
        let mut second = Box::pin(requests.request(1, async {}));
        assert!(second.as_mut().poll(&mut cx).is_pending());
        drop(first);
        requests.remove(&1).unwrap().send(6).unwrap();
        assert_eq!(second.as_mut().poll(&mut cx), std::task::Poll::Ready(Ok(6)));
        let mut fast = Box::pin(requests.request(1, async {
            requests.remove(&1).unwrap().send(7).unwrap();
        }));
        assert_eq!(fast.as_mut().poll(&mut cx), std::task::Poll::Ready(Ok(7)));
    }
}
