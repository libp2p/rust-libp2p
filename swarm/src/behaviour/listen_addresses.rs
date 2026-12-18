use std::collections::{HashMap, HashSet, hash_map::Entry};

use libp2p_core::{Multiaddr, transport::ListenerId};

use crate::behaviour::{ExpiredListenAddr, FromSwarm, NewListenAddr};

/// Utility struct for tracking the addresses a [`Swarm`](crate::Swarm) is listening on.
#[derive(Debug, Default, Clone)]
pub struct ListenAddresses {
    /// Each address maps to the listeners that currently report it. Several listeners can share
    /// one address, for example two TCP listeners bound to the same port.
    addresses: HashMap<Multiaddr, HashSet<ListenerId>>,
}

impl ListenAddresses {
    /// Returns an [`Iterator`] over all listen addresses.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = &Multiaddr> {
        self.addresses.keys()
    }

    /// Feed a [`FromSwarm`] event to this struct.
    ///
    /// Returns whether the event changed our set of listen addresses.
    pub fn on_swarm_event(&mut self, event: &FromSwarm) -> bool {
        match event {
            FromSwarm::NewListenAddr(NewListenAddr { listener_id, addr }) => {
                match self.addresses.entry((*addr).clone()) {
                    Entry::Occupied(mut entry) => {
                        entry.get_mut().insert(*listener_id);
                        false
                    }
                    Entry::Vacant(entry) => {
                        entry.insert(HashSet::from([*listener_id]));
                        true
                    }
                }
            }
            FromSwarm::ExpiredListenAddr(ExpiredListenAddr { listener_id, addr }) => {
                let Some(listeners) = self.addresses.get_mut(*addr) else {
                    return false;
                };
                listeners.remove(listener_id);
                if listeners.is_empty() {
                    self.addresses.remove(*addr);
                    return true;
                }
                false
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use libp2p_core::multiaddr::Protocol;

    use super::*;

    #[test]
    fn new_listen_addr_returns_correct_changed_value() {
        let mut addresses = ListenAddresses::default();
        let id = ListenerId::next();

        let changed = addresses.on_swarm_event(&new_listen_addr(id));
        assert!(changed);

        let changed = addresses.on_swarm_event(&new_listen_addr(id));
        assert!(!changed)
    }

    #[test]
    fn expired_listen_addr_returns_correct_changed_value() {
        let mut addresses = ListenAddresses::default();
        let id = ListenerId::next();
        addresses.on_swarm_event(&new_listen_addr(id));

        let changed = addresses.on_swarm_event(&expired_listen_addr(id));
        assert!(changed);

        let changed = addresses.on_swarm_event(&expired_listen_addr(id));
        assert!(!changed)
    }

    #[test]
    fn shared_address_is_kept_until_last_listener_expires() {
        let mut addresses = ListenAddresses::default();
        let first = ListenerId::next();
        let second = ListenerId::next();

        assert!(addresses.on_swarm_event(&new_listen_addr(first)));
        assert!(!addresses.on_swarm_event(&new_listen_addr(second)));
        assert_eq!(addresses.iter().len(), 1);

        assert!(!addresses.on_swarm_event(&expired_listen_addr(first)));
        assert_eq!(addresses.iter().collect::<Vec<_>>(), [&*MEMORY_ADDR]);

        assert!(addresses.on_swarm_event(&expired_listen_addr(second)));
        assert_eq!(addresses.iter().len(), 0);
    }

    #[test]
    fn expiry_from_unknown_listener_is_ignored() {
        let mut addresses = ListenAddresses::default();
        addresses.on_swarm_event(&new_listen_addr(ListenerId::next()));

        let changed = addresses.on_swarm_event(&expired_listen_addr(ListenerId::next()));
        assert!(!changed);
        assert_eq!(addresses.iter().len(), 1);
    }

    fn new_listen_addr(listener_id: ListenerId) -> FromSwarm<'static> {
        FromSwarm::NewListenAddr(NewListenAddr {
            listener_id,
            addr: &MEMORY_ADDR,
        })
    }

    fn expired_listen_addr(listener_id: ListenerId) -> FromSwarm<'static> {
        FromSwarm::ExpiredListenAddr(ExpiredListenAddr {
            listener_id,
            addr: &MEMORY_ADDR,
        })
    }

    static MEMORY_ADDR: std::sync::LazyLock<Multiaddr> =
        std::sync::LazyLock::new(|| Multiaddr::empty().with(Protocol::Memory(1000)));
}
