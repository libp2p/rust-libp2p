use core::slice;
use std::collections::{BTreeSet, HashMap, HashSet};

use libp2p_core::{Multiaddr, PeerId};
use libp2p_swarm::{ConnectionId, NetworkBehaviour, ToSwarm};

use crate::{
    ConfigBuilder, Event, TopicHash, ValidationMode,
    behaviour::tests::{
        DefaultBehaviourTestBuilder, add_peer_with_addr_and_kind, count_control_msgs,
        random_message,
    },
    handler::HandlerEvent,
    partial_messages::{
        DEFAULT_PARTIAL_TTL, Metadata, Partial, PartialAction, PartialError, PartialMessage,
        PublishAction, ReceivedAction, State,
    },
    types::{IHave, PeerKind, RpcIn, RpcOut, SubscriptionOpts},
};

/// A simple bitmap-based test implementation of the `Partial` trait.
/// Uses a fixed number of parts where each part is represented by a bit in a u8 bitmap.
#[derive(Clone, Debug)]
pub(crate) struct Bitmap {
    /// Unique identifier for the message group
    group_id: [u8; 8],
    /// Bitmap of which parts this message has (1 = has, 0 = missing)
    metadata: u8,
    /// The actual part data (indexed 0-7)
    parts: [[u8; 1024]; 8],
}

impl Bitmap {
    pub(crate) fn new(group_id: [u8; 8]) -> Self {
        Self {
            parts: [[0; 1024]; 8],
            metadata: 0,
            group_id,
        }
    }

    /// Fill the bitmap parts according to the provided metadata.
    pub(crate) fn fill_parts(&mut self, metadata: u8) {
        // Convert group_id to u64 using big-endian
        let start = u64::from_be_bytes(self.group_id);
        self.metadata |= metadata;

        for (i, p) in self.parts.iter_mut().enumerate() {
            // Part is not included in the metadata,
            // skip filling it.
            if (metadata & (1 << i)) == 0 {
                continue;
            }

            let mut part = [0u8; 1024];

            for (counter, j) in (start + (i as u64) * (1024 / 8)..).zip(0..(1024 / 8)) {
                let bytes = counter.to_be_bytes();
                let offset = j * 8;
                part[offset..offset + 8].copy_from_slice(&bytes);
            }

            *p = part;
        }
    }

    /// Extend our partial data from a received message.
    pub(crate) fn extend_from_encoded_partial_message(
        &mut self,
        data: &[u8],
    ) -> Result<(), PartialError> {
        if data.len() < 1 + self.group_id.len() {
            return Err(PartialError::InvalidFormat);
        }

        let bitmap = data[0];
        let data = &data[1..];
        let (data, group_id) = data.split_at(data.len() - self.group_id.len());
        if group_id != self.group_id {
            return Err(PartialError::WrongGroup {
                received: group_id.to_vec(),
            });
        }

        if data.len() % 1024 != 0 {
            return Err(PartialError::InvalidFormat);
        }

        let mut offset = 0;
        for (i, field) in self.parts.iter_mut().enumerate() {
            if (bitmap >> i) & 1 == 0 {
                continue;
            }

            if (self.metadata >> i) & 1 == 1 {
                continue; // we already have this
            }

            if offset + 1024 > data.len() {
                return Err(PartialError::InvalidFormat);
            }

            self.metadata |= 1 << i;
            field.copy_from_slice(&data[offset..offset + 1024]);
            offset += 1024;
        }

        Ok(())
    }
}

impl Partial for Bitmap {
    fn group_id(&self) -> Vec<u8> {
        self.group_id.to_vec()
    }

    fn metadata(&self) -> Box<dyn Metadata> {
        Box::new(MetadataBitmap {
            bitmap: [self.metadata; 1],
        })
    }

    fn partial_action_from_metadata(
        &self,
        _peer_id: PeerId,
        metadata: Option<&[u8]>,
    ) -> Result<PartialAction, PartialError> {
        let metadata = metadata.unwrap_or(&[0u8]);

        if metadata.len() != 1 {
            return Err(PartialError::InvalidFormat);
        }

        let bitmap = metadata[0];
        let mut response_bitmap: u8 = 0;

        let part_count = bitmap.count_ones() as usize;
        let mut data = Vec::with_capacity(1 + 1024 * part_count + self.group_id.len());

        let mut peer_has_useful_data = false;
        data.push(0);

        for (i, field) in self.parts.iter().enumerate() {
            if (bitmap >> i) & 1 != 0 {
                if !peer_has_useful_data && (self.metadata >> i) & 1 == 0 {
                    // They have something we don't
                    peer_has_useful_data = true;
                }

                // They have this part
                continue;
            }
            if (self.metadata >> i) & 1 == 0 {
                continue; // Not available
            }

            response_bitmap |= 1 << i;

            data.extend_from_slice(field);
        }

        if response_bitmap == 0 {
            return Ok(PartialAction {
                need: peer_has_useful_data,
                send: None,
            });
        }

        // Set the correct bitmap in the first byte
        data[0] = response_bitmap;
        data.extend_from_slice(&self.group_id);
        let bitmap = MetadataBitmap {
            bitmap: [metadata[0] | response_bitmap],
        };

        Ok(PartialAction {
            need: peer_has_useful_data,
            send: Some((data, Box::new(bitmap))),
        })
    }
}

#[derive(Debug)]
struct MetadataBitmap {
    bitmap: [u8; 1],
}

impl Metadata for MetadataBitmap {
    fn as_slice(&self) -> &[u8] {
        self.bitmap.as_slice()
    }

    fn update_from_data(&mut self, data: &[u8]) -> Result<(), PartialError> {
        self.bitmap[0] |= data[0];
        Ok(())
    }

    fn update(&mut self, data: &[u8]) -> Result<bool, PartialError> {
        if data.len() != 1 {
            return Err(PartialError::InvalidFormat);
        }

        let before = self.bitmap[0];
        self.bitmap[0] |= data[0];
        Ok(self.bitmap[0] != before)
    }
}

/// Verifies that:
/// - A peer (peer1) with a complete message publishes it to a peer with no parts.
/// - A second peer (peer2), starting with an empty message, requests all missing parts.
/// - Peer2 successfully reconstructs the full message from the parts received from peer1.
#[test]
fn test_full_data_provider_to_requester() {
    let topic_hash = TopicHash::from_raw("test-topic");
    let group_id: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
    let peer1 = PeerId::random();
    let peer2 = PeerId::random();

    let mut state1 = State::default();
    let mut state2 = State::default();
    // Both enable partial support for the topic.
    state1.enable_partials_for_topic(topic_hash.clone(), true);
    state2.enable_partials_for_topic(topic_hash.clone(), true);

    // Set up peer subscriptions (each knows about the other)
    state1.peer_subscribed(
        &peer2,
        topic_hash.clone(),
        SubscriptionOpts {
            requests_partial: true,
            supports_partial: true,
        },
    );

    state2.peer_subscribed(
        &peer1,
        topic_hash.clone(),
        SubscriptionOpts {
            requests_partial: true,
            supports_partial: true,
        },
    );

    // Peer1 has the full message (all 8 parts = 0b11111111)
    let mut full_message = Bitmap::new(group_id);
    full_message.fill_parts(0b11111111);

    let mut empty_message = Bitmap::new(group_id);
    // Peer1 publishes its full message
    let actions1 = state1
        .handle_publish(
            topic_hash.clone(),
            full_message.clone(),
            HashSet::from([peer2]),
        )
        .expect("Publish should succeed");

    // Verify peer1 sent a partial message with data
    assert_eq!(actions1.len(), 1, "Should have one action");
    let PublishAction::SendMessage {
        peer_id: sent_peer,
        rpc: sent_rpc,
    } = &actions1[0]
    else {
        panic!("Expected SendMessage action");
    };

    assert_eq!(*sent_peer, peer2, "Should send to peer2");

    let RpcOut::PartialMessage(partial_msg) = sent_rpc else {
        panic!("Expected PartialMessage");
    };

    assert!(partial_msg.body.is_some(), "Should include body with data");
    assert!(
        partial_msg.metadata.is_some(),
        "Should include metadata (bitmap)"
    );

    // Peer2 publishes its empty message (requesting data)
    let actions2 = state2
        .handle_publish(
            topic_hash.clone(),
            empty_message.clone(),
            HashSet::from([peer1]),
        )
        .expect("Publish should succeed");
    // Peer2 should send a metadata-only message (requesting parts)
    assert_eq!(actions2.len(), 1, "Should have one action");
    let partial_msg2 = match &actions2[0] {
        PublishAction::SendMessage { rpc, .. } => match rpc {
            RpcOut::PartialMessage(pm) => pm,
            _ => panic!("Expected PartialMessage"),
        },
        _ => panic!("Expected SendMessage action"),
    };

    // Body should be None since peer2 has nothing to send
    assert!(
        partial_msg2.body.is_none(),
        "Peer2 should not send body (has no data)"
    );
    // Metadata should be 0 as peer2 doesn't have any part.
    assert_eq!(partial_msg2.metadata, Some(vec![0]));

    // Extract body and verify peer2 can reconstruct the full message
    // Simulate peer2 receiving the partial message from peer1
    let mut actions = state2.handle_received(peer1, partial_msg.clone());
    let ReceivedAction::EmitEvent {
        topic_hash: received_topic,
        peer_id: received_peer,
        group_id: received_group_id,
        message: Some(received_message),
        metadata: received_metadata,
    } = actions
        .pop()
        .expect("Peer2 handle_receive should have a single EmitEvent received action")
    else {
        panic!("Expected Emit Event since peer 2 doesn't have any part");
    };

    assert!(
        actions.is_empty(),
        "Peer2 handle_received action should only be EmitEvent"
    );

    assert_eq!(received_topic, topic_hash);
    assert_eq!(received_group_id, group_id);
    assert_eq!(received_peer, peer1);
    assert_eq!(received_metadata, Some(vec![0b11111111]));

    empty_message
        .extend_from_encoded_partial_message(&received_message)
        .expect("Should decode received data");
    assert_eq!(
        empty_message.metadata, 0b11111111,
        "Peer2 should have all 8 parts after receiving missing ones"
    );
}

/// Verifies that:
/// - Peer1 with all parts only sends the parts that peer2 is missing.
/// - Peer2 (with parts 0,2,4,6 = 0b01010101) receives only parts 1,3,5,7 (0b10101010).
/// - Peer2 successfully reconstructs the full message via handle_received.
#[test]
fn test_overlap_exchange() {
    let topic_hash = TopicHash::from_raw("test-topic");
    let group_id: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
    let peer1 = PeerId::random();
    let peer2 = PeerId::random();
    let mut state1 = State::default();
    let mut state2 = State::default();
    state1.enable_partials_for_topic(topic_hash.clone(), true);
    state2.enable_partials_for_topic(topic_hash.clone(), true);
    state1.peer_subscribed(
        &peer2,
        topic_hash.clone(),
        SubscriptionOpts {
            requests_partial: true,
            supports_partial: true,
        },
    );
    state2.peer_subscribed(
        &peer1,
        topic_hash.clone(),
        SubscriptionOpts {
            requests_partial: true,
            supports_partial: true,
        },
    );
    // Peer1 has all 8 parts
    let mut full_message = Bitmap::new(group_id);
    full_message.fill_parts(0b11111111);
    // Peer2 has only even parts (0,2,4,6)
    let mut peer2_message = Bitmap::new(group_id);
    peer2_message.fill_parts(0b01010101);
    // Peer2 publishes its partial message
    let actions2 = state2
        .handle_publish(
            topic_hash.clone(),
            peer2_message.clone(),
            HashSet::from([peer1]),
        )
        .expect("Publish should succeed");
    assert_eq!(actions2.len(), 1);
    let PublishAction::SendMessage {
        rpc: RpcOut::PartialMessage(partial_msg2),
        ..
    } = &actions2[0]
    else {
        panic!("Expected SendMessage with PartialMessage");
    };
    // Peer2 sends even parts
    assert!(partial_msg2.body.is_some());
    assert_eq!(partial_msg2.body.as_ref().unwrap()[0], 0b01010101);
    assert_eq!(partial_msg2.metadata, Some(vec![0b01010101]));

    // State1 receives peer2's partial first, so it learns peer2 already has even parts.
    let mut received_actions1 = state1.handle_received(peer2, partial_msg2.clone());
    assert_eq!(
        received_actions1.len(),
        1,
        "Should have only EmitEvent action before local publish is cached"
    );
    assert!(
        matches!(
            received_actions1.remove(0),
            ReceivedAction::EmitEvent { .. }
        ),
        "Expected EmitEvent"
    );

    // Peer1 now publishes its full message and should send only what peer2 is missing.
    let actions1 = state1
        .handle_publish(
            topic_hash.clone(),
            full_message.clone(),
            HashSet::from([peer2]),
        )
        .expect("Publish should succeed");
    assert_eq!(actions1.len(), 1);
    let PublishAction::SendMessage {
        rpc: RpcOut::PartialMessage(partial_msg1),
        ..
    } = &actions1[0]
    else {
        panic!("Expected SendMessage with PartialMessage");
    };
    assert!(partial_msg1.body.is_some());
    assert_eq!(partial_msg1.body.as_ref().unwrap()[0], 0b10101010);

    // State2 receives peer1's response with missing odd parts
    // State2 has even parts cached, should emit event with received data
    let mut received_actions2 = state2.handle_received(peer1, partial_msg1.clone());
    // State2 should only emit event (it has even parts and receives only missing odd parts).
    // No response is needed because peer1 already has all parts.
    assert_eq!(
        received_actions2.len(),
        1,
        "Should have only EmitEvent action"
    );
    let ReceivedAction::EmitEvent {
        topic_hash: received_topic,
        peer_id: received_peer,
        group_id: received_group_id,
        message: received_message,
        metadata: received_metadata,
    } = received_actions2.remove(0)
    else {
        panic!("Expected EmitEvent");
    };
    assert_eq!(received_topic, topic_hash);
    assert_eq!(received_peer, peer1);
    assert_eq!(received_group_id, group_id);
    assert_eq!(received_metadata, Some(vec![0b11111111]));

    let received_body = received_message.expect("Should have body");
    assert_eq!(
        received_body[0], 0b10101010,
        "Should receive only missing odd parts"
    );
    // Peer2 extends its message with received data
    peer2_message
        .extend_from_encoded_partial_message(&received_body)
        .expect("Should decode received data");
    assert_eq!(
        peer2_message.metadata, 0b11111111,
        "Peer2 should have all 8 parts after receiving from peer1"
    );
}

/// Verifies that:
/// - Peer1 has even parts (0,2,4,6 = 0b01010101).
/// - Peer2 has odd parts (1,3,5,7 = 0b10101010).
/// - Each peer emits the data it needs and does not send a redundant response because publish-time
///   peer metadata already records what the other side has received.
/// - Both peers can reconstruct the full message.
#[test]
fn test_symmetric_half_exchange() {
    let topic_hash = TopicHash::from_raw("test-topic");
    let group_id: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
    let peer1 = PeerId::random();
    let peer2 = PeerId::random();
    let mut state1 = State::default();
    let mut state2 = State::default();
    state1.enable_partials_for_topic(topic_hash.clone(), true);
    state2.enable_partials_for_topic(topic_hash.clone(), true);
    state1.peer_subscribed(
        &peer2,
        topic_hash.clone(),
        SubscriptionOpts {
            requests_partial: true,
            supports_partial: true,
        },
    );
    state2.peer_subscribed(
        &peer1,
        topic_hash.clone(),
        SubscriptionOpts {
            requests_partial: true,
            supports_partial: true,
        },
    );
    // Peer1 has even parts (0,2,4,6)
    let mut peer1_message = Bitmap::new(group_id);
    peer1_message.fill_parts(0b01010101);
    // Peer2 has odd parts (1,3,5,7)
    let mut peer2_message = Bitmap::new(group_id);
    peer2_message.fill_parts(0b10101010);
    // Both publish their partials
    let actions1 = state1
        .handle_publish(
            topic_hash.clone(),
            peer1_message.clone(),
            HashSet::from([peer2]),
        )
        .expect("Publish should succeed");
    let actions2 = state2
        .handle_publish(
            topic_hash.clone(),
            peer2_message.clone(),
            HashSet::from([peer1]),
        )
        .expect("Publish should succeed");
    assert_eq!(actions1.len(), 1);
    assert_eq!(actions2.len(), 1);
    let PublishAction::SendMessage {
        rpc: RpcOut::PartialMessage(partial_msg1),
        ..
    } = &actions1[0]
    else {
        panic!("Expected SendMessage with PartialMessage from peer1");
    };
    let PublishAction::SendMessage {
        rpc: RpcOut::PartialMessage(partial_msg2),
        ..
    } = &actions2[0]
    else {
        panic!("Expected SendMessage with PartialMessage from peer2");
    };
    // Verify each sends their respective parts
    assert_eq!(
        partial_msg1.body.as_ref().unwrap()[0],
        0b01010101,
        "Peer1 sends even parts"
    );
    assert_eq!(
        partial_msg2.body.as_ref().unwrap()[0],
        0b10101010,
        "Peer2 sends odd parts"
    );

    // State1 receives peer2's odd parts.
    // Since state1 already published its even parts to peer2, peer metadata indicates
    // peer2 already has them, so no redundant response should be sent.
    let mut received_actions1 = state1.handle_received(peer2, partial_msg2.clone());
    assert_eq!(received_actions1.len(), 1, "Should have only EmitEvent");
    let ReceivedAction::EmitEvent {
        topic_hash: received_topic1,
        peer_id: received_peer1,
        group_id: received_group_id1,
        message: received_message1,
        metadata: received_metadata1,
    } = received_actions1.remove(0)
    else {
        panic!("Expected EmitEvent as first action");
    };
    assert_eq!(received_topic1, topic_hash);
    assert_eq!(received_peer1, peer2);
    assert_eq!(received_group_id1, group_id);
    assert_eq!(received_metadata1, Some(vec![0b10101010]));
    let received_body1 = received_message1.expect("Should have body");
    assert_eq!(received_body1[0], 0b10101010, "Should receive odd parts");

    // Peer1 extends its message with received odd parts
    peer1_message
        .extend_from_encoded_partial_message(&received_body1)
        .expect("Should decode received data");
    assert_eq!(
        peer1_message.metadata, 0b11111111,
        "Peer1 should have all 8 parts after receiving odd parts"
    );
    // State2 receives peer1's even parts.
    // Similarly, no redundant response should be sent.
    let mut received_actions2 = state2.handle_received(peer1, partial_msg1.clone());
    assert_eq!(received_actions2.len(), 1, "Should have only EmitEvent");
    let ReceivedAction::EmitEvent {
        topic_hash: received_topic2,
        peer_id: received_peer2,
        group_id: received_group_id2,
        message: received_message2,
        metadata: received_metadata2,
    } = received_actions2.remove(0)
    else {
        panic!("Expected EmitEvent as first action");
    };
    assert_eq!(received_topic2, topic_hash);
    assert_eq!(received_peer2, peer1);
    assert_eq!(received_group_id2, group_id);
    assert_eq!(received_metadata2, Some(vec![0b01010101]));
    let received_body2 = received_message2.expect("Should have body");
    assert_eq!(received_body2[0], 0b01010101, "Should receive even parts");

    // Peer2 extends its message with received even parts
    peer2_message
        .extend_from_encoded_partial_message(&received_body2)
        .expect("Should decode received data");
    assert_eq!(
        peer2_message.metadata, 0b11111111,
        "Peer2 should have all 8 parts after receiving even parts"
    );
}

/// Verifies that:
/// - Both peers have the same parts (0,2,4,6 = 0b01010101).
/// - No body should be sent in handle_received since neither has data the other needs.
#[test]
fn test_no_redundant_transfer() {
    let topic_hash = TopicHash::from_raw("test-topic");
    let group_id: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
    let peer1 = PeerId::random();
    let peer2 = PeerId::random();
    let mut state1 = State::default();
    let mut state2 = State::default();
    state1.enable_partials_for_topic(topic_hash.clone(), true);
    state2.enable_partials_for_topic(topic_hash.clone(), true);
    state1.peer_subscribed(
        &peer2,
        topic_hash.clone(),
        SubscriptionOpts {
            requests_partial: true,
            supports_partial: true,
        },
    );
    state2.peer_subscribed(
        &peer1,
        topic_hash.clone(),
        SubscriptionOpts {
            requests_partial: true,
            supports_partial: true,
        },
    );
    // Both have the same even parts
    let mut peer1_message = Bitmap::new(group_id);
    peer1_message.fill_parts(0b01010101);
    let mut peer2_message = Bitmap::new(group_id);
    peer2_message.fill_parts(0b01010101);
    // Both publish their partials
    let actions1 = state1
        .handle_publish(
            topic_hash.clone(),
            peer1_message.clone(),
            HashSet::from([peer2]),
        )
        .expect("Publish should succeed");
    let actions2 = state2
        .handle_publish(
            topic_hash.clone(),
            peer2_message.clone(),
            HashSet::from([peer1]),
        )
        .expect("Publish should succeed");
    assert_eq!(actions1.len(), 1);
    assert_eq!(actions2.len(), 1);
    let PublishAction::SendMessage {
        rpc: RpcOut::PartialMessage(partial_msg1),
        ..
    } = &actions1[0]
    else {
        panic!("Expected SendMessage with PartialMessage from peer1");
    };
    let PublishAction::SendMessage {
        rpc: RpcOut::PartialMessage(partial_msg2),
        ..
    } = &actions2[0]
    else {
        panic!("Expected SendMessage with PartialMessage from peer2");
    };
    // Both send even parts
    assert_eq!(partial_msg1.body.as_ref().unwrap()[0], 0b01010101);
    assert_eq!(partial_msg2.body.as_ref().unwrap()[0], 0b01010101);
    // State1 receives peer2's message (same parts)
    // Should return empty - no new data to emit, nothing to send
    let received_actions1 = state1.handle_received(peer2, partial_msg2.clone());
    assert!(
        received_actions1.is_empty(),
        "Should have no actions - peer2 has same data as peer1"
    );
    // State2 receives peer1's message (same parts)
    // Should return empty - no new data to emit, nothing to send
    let received_actions2 = state2.handle_received(peer1, partial_msg1.clone());
    assert!(
        received_actions2.is_empty(),
        "Should have no actions - peer1 has same data as peer2"
    );
}

/// Verifies that:
/// - After TTL expires, cached partials are cleaned up.
/// - Before TTL expiry, a peer metadata update triggers `Publish` when local cache exists.
/// - After TTL expiry, the same input yields only `EmitEvent` because local cache is gone.
#[test]
fn test_heartbeat_ttl_expiry() {
    let topic_hash = TopicHash::from_raw("test-topic");
    let group_id: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
    let peer2 = PeerId::random();
    let peer3 = PeerId::random();
    let mut state1 = State::default();
    state1.enable_partials_for_topic(topic_hash.clone(), true);
    state1.peer_subscribed(
        &peer2,
        topic_hash.clone(),
        SubscriptionOpts {
            requests_partial: true,
            supports_partial: true,
        },
    );
    state1.peer_subscribed(
        &peer3,
        topic_hash.clone(),
        SubscriptionOpts {
            requests_partial: true,
            supports_partial: true,
        },
    );

    let mut message = Bitmap::new(group_id);
    message.fill_parts(0b11111111);
    // Publish to a different peer to populate local cache without syncing peer2 state.
    let _actions = state1
        .handle_publish(topic_hash.clone(), message, HashSet::from([peer3]))
        .expect("Publish should succeed");

    // Receive a partial from peer2 - since we have a cached local partial,
    // this should return Publish (responding with our data)
    let peer2_partial = PartialMessage {
        group_id: group_id.to_vec(),
        topic_hash: topic_hash.clone(),
        body: None,
        metadata: Some(vec![0b00000000]), // peer2 has nothing
    };
    let received_actions = state1.handle_received(peer2, peer2_partial.clone());
    // Should have Publish action (we have cached data to send)
    assert!(
        received_actions
            .iter()
            .any(|a| matches!(a, ReceivedAction::Publish(_))),
        "Before TTL expiry: should return Publish since we have cached local partial"
    );
    // Create empty mesh/fanout for heartbeat (no gossip, just TTL decrement)
    let empty_mesh = std::collections::HashMap::new();
    let empty_fanout = std::collections::HashMap::new();
    // Run heartbeats until TTL expires (DEFAULT_PARTIAL_TTL = 5)
    for _ in 0..DEFAULT_PARTIAL_TTL {
        let _ = state1.heartbeat(&empty_mesh, &empty_fanout, 0, 0.0, 100);
    }
    // Now receive the same partial again - since local cache expired,
    // this should return EmitEvent (as if first time seeing this group_id)
    let received_actions_after = state1.handle_received(peer2, peer2_partial.clone());
    // Should have EmitEvent (no cached local partial anymore)
    assert_eq!(received_actions_after.len(), 1);
    assert!(
        received_actions_after
            .iter()
            .any(|a| matches!(a, ReceivedAction::EmitEvent { .. })),
        "After TTL expiry: should return EmitEvent since local partial cache expired"
    );
}

/// Verifies that:
/// - When a peer disconnects, all its partial message state is cleaned up.
/// - This follows the same behavior as full messages.
/// - After disconnect and reconnect, we re-send all data (no knowledge of what peer has).
#[test]
fn test_peer_disconnect_cleanup() {
    let topic_hash = TopicHash::from_raw("test-topic");
    let group_id: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
    let peer2 = PeerId::random();
    let mut state1 = State::default();
    state1.enable_partials_for_topic(topic_hash.clone(), true);
    state1.peer_subscribed(
        &peer2,
        topic_hash.clone(),
        SubscriptionOpts {
            requests_partial: true,
            supports_partial: true,
        },
    );

    // Receive peer2 metadata first so state1 learns what peer2 already has.
    let peer2_partial = PartialMessage {
        group_id: group_id.to_vec(),
        topic_hash: topic_hash.clone(),
        body: None,
        metadata: Some(vec![0b01010101]), // peer2 has even parts
    };
    let actions = state1.handle_received(peer2, peer2_partial.clone());
    assert_eq!(actions.len(), 1);
    assert!(
        matches!(&actions[0], ReceivedAction::EmitEvent { .. }),
        "Without a local cached partial, should only emit event"
    );

    // Publish a full local partial; state1 should send only what peer2 is missing.
    let mut message = Bitmap::new(group_id);
    message.fill_parts(0b11111111);
    let actions = state1
        .handle_publish(topic_hash.clone(), message.clone(), HashSet::from([peer2]))
        .expect("Publish should succeed");
    assert_eq!(actions.len(), 1);
    let PublishAction::SendMessage {
        peer_id,
        rpc: RpcOut::PartialMessage(partial_msg),
    } = &actions[0]
    else {
        panic!("Expected SendMessage with PartialMessage");
    };
    assert_eq!(*peer_id, peer2);
    let body = partial_msg.body.as_ref().expect("Should have body");
    assert_eq!(
        body[0], 0b10101010,
        "Should send only missing parts while peer metadata is known"
    );

    // Now disconnect peer2
    state1.peer_disconnected(peer2);
    // Re-subscribe peer2 (simulating reconnection)
    state1.peer_subscribed(
        &peer2,
        topic_hash.clone(),
        SubscriptionOpts {
            requests_partial: true,
            supports_partial: true,
        },
    );
    // Re-publishing the identical partial would be skipped as stale, so verify cleanup via
    // heartbeat re-gossip instead: since peer2's metadata was wiped on disconnect, heartbeat
    // should re-send all parts. (If the state had been preserved, heartbeat would send nothing
    // because publish_action would find nothing new for peer2.)
    let empty_mesh = HashMap::new();
    let empty_fanout = HashMap::new();
    let actions = state1.heartbeat(&empty_mesh, &empty_fanout, 10, 1.0, 100);
    let partial_msg = actions
        .iter()
        .find_map(|action| match action {
            PublishAction::SendMessage {
                peer_id,
                rpc: RpcOut::PartialMessage(pm),
            } if *peer_id == peer2 => Some(pm),
            _ => None,
        })
        .expect("Reconnected peer should be re-gossiped the partial via heartbeat");
    // Should send all parts since peer2's metadata was wiped on disconnect.
    let body = partial_msg.body.as_ref().expect("Should have body");
    assert_eq!(
        body[0], 0b11111111,
        "Should re-send all parts after reconnect (peer metadata was cleaned up)"
    );
}

/// Verifies that:
/// - When a peer unsubscribes from a topic, their partial message state for that topic is cleaned
///   up.
/// - After the peer re-subscribes, we treat them as fresh (no knowledge of what they have).
#[test]
fn test_peer_unsubscribed_cleanup() {
    let topic_hash = TopicHash::from_raw("test-topic");
    let group_id: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
    let peer2 = PeerId::random();
    let mut state1 = State::default();
    state1.enable_partials_for_topic(topic_hash.clone(), true);
    state1.peer_subscribed(
        &peer2,
        topic_hash.clone(),
        SubscriptionOpts {
            requests_partial: true,
            supports_partial: true,
        },
    );
    // Publish a partial to establish state with peer2
    let mut message = Bitmap::new(group_id);
    message.fill_parts(0b11111111);
    let _actions = state1
        .handle_publish(topic_hash.clone(), message, HashSet::from([peer2]))
        .expect("Publish should succeed");
    // Receive a partial from peer2 to create remote partial state
    let peer2_partial = PartialMessage {
        group_id: group_id.to_vec(),
        topic_hash: topic_hash.clone(),
        body: Some(vec![0]),
        metadata: Some(vec![0b01010101]), // peer2 has even parts
    };
    let _ = state1.handle_received(peer2, peer2_partial.clone());
    // Peer2 unsubscribes from the topic
    state1.peer_unsubscribed(peer2, &topic_hash);
    // Peer2 re-subscribes to the topic
    state1.peer_subscribed(
        &peer2,
        topic_hash.clone(),
        SubscriptionOpts {
            requests_partial: true,
            supports_partial: true,
        },
    );
    // Re-publishing the identical partial would be skipped as stale, so verify cleanup via
    // heartbeat re-gossip instead: since peer2's metadata was wiped on unsubscribe, heartbeat
    // should re-send all parts. (If the state had been preserved, heartbeat would send nothing
    // because publish_action would find nothing new for peer2.)
    let empty_mesh = HashMap::new();
    let empty_fanout = HashMap::new();
    let actions = state1.heartbeat(&empty_mesh, &empty_fanout, 10, 1.0, 100);
    let partial_msg = actions
        .iter()
        .find_map(|action| match action {
            PublishAction::SendMessage {
                peer_id,
                rpc: RpcOut::PartialMessage(pm),
            } if *peer_id == peer2 => Some(pm),
            _ => None,
        })
        .expect("Re-subscribed peer should be re-gossiped the partial via heartbeat");
    // Should send all parts since peer2's metadata was wiped on unsubscribe.
    let body = partial_msg.body.as_ref().expect("Should have body");
    assert_eq!(
        body[0], 0b11111111,
        "Should re-send all parts after peer re-subscribes (peer metadata was cleaned up)"
    );
}

/// Verifies that:
/// - When a peer unsubscribes from one topic, their state for other topics is preserved.
/// - We still know what parts they have for topics they remain subscribed to.
#[test]
fn test_peer_unsubscribed_preserves_other_topics() {
    let topic1 = TopicHash::from_raw("topic-1");
    let topic2 = TopicHash::from_raw("topic-2");
    let group_id: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
    let peer2 = PeerId::random();
    let mut state1 = State::default();
    // Enable partial support for both topics.
    state1.enable_partials_for_topic(topic1.clone(), true);
    state1.enable_partials_for_topic(topic2.clone(), true);
    // Peer2 subscribes to both topics
    state1.peer_subscribed(
        &peer2,
        topic1.clone(),
        SubscriptionOpts {
            requests_partial: true,
            supports_partial: true,
        },
    );
    state1.peer_subscribed(
        &peer2,
        topic2.clone(),
        SubscriptionOpts {
            requests_partial: true,
            supports_partial: true,
        },
    );
    // Publish partials on both topics
    let mut message = Bitmap::new(group_id);
    message.fill_parts(0b11111111);
    let _actions1 = state1
        .handle_publish(topic1.clone(), message.clone(), HashSet::from([peer2]))
        .expect("Publish should succeed");
    // Receive partials from peer2 on both topics (peer2 has even parts on both)
    let peer2_partial_topic1 = PartialMessage {
        group_id: group_id.to_vec(),
        topic_hash: topic1.clone(),
        body: Some(vec![0]),
        metadata: Some(vec![0b01010101]),
    };
    let _ = state1.handle_received(peer2, peer2_partial_topic1);
    let peer2_partial_topic2 = PartialMessage {
        group_id: group_id.to_vec(),
        topic_hash: topic2.clone(),
        body: Some(vec![0]),
        metadata: Some(vec![0b01010101]),
    };
    let _ = state1.handle_received(peer2, peer2_partial_topic2);
    // Peer2 unsubscribes from topic1 only
    state1.peer_unsubscribed(peer2, &topic1);
    // Re-subscribe peer2 to topic1.
    state1.peer_subscribed(
        &peer2,
        topic1.clone(),
        SubscriptionOpts {
            requests_partial: true,
            supports_partial: true,
        },
    );
    // Publish on topic2 first - peer2's state there was preserved, so we should send only the
    // missing parts. Done before the topic1 heartbeat check so the heartbeat does not alter
    // peer2's topic2 state.
    let actions2 = state1
        .handle_publish(topic2.clone(), message, HashSet::from([peer2]))
        .expect("Publish should succeed");
    let PublishAction::SendMessage {
        rpc: RpcOut::PartialMessage(partial_msg2),
        ..
    } = &actions2[0]
    else {
        panic!("Expected SendMessage with PartialMessage");
    };
    // Topic2: Should send only odd parts (peer2's state preserved, they have even parts)
    let body2 = partial_msg2.body.as_ref().expect("Should have body");
    assert_eq!(
        body2[0], 0b10101010,
        "Topic2: Should send only missing parts (peer metadata preserved)"
    );
    // Topic1: peer2's state was cleared on unsubscribe. Re-publishing the identical partial
    // would be skipped as stale, so verify cleanup via heartbeat re-gossip instead: peer2
    // should be re-sent all parts on topic1.
    let empty_mesh = HashMap::new();
    let empty_fanout = HashMap::new();
    let actions1 = state1.heartbeat(&empty_mesh, &empty_fanout, 10, 1.0, 100);
    let partial_msg1 = actions1
        .iter()
        .find_map(|action| match action {
            PublishAction::SendMessage {
                peer_id,
                rpc: RpcOut::PartialMessage(pm),
            } if *peer_id == peer2 && pm.topic_hash == topic1 => Some(pm),
            _ => None,
        })
        .expect("topic1 should be re-gossiped to the re-subscribed peer via heartbeat");
    // Topic1: Should re-send all parts (state was cleared on unsubscribe).
    let body1 = partial_msg1.body.as_ref().expect("Should have body");
    assert_eq!(
        body1[0], 0b11111111,
        "Topic1: Should re-send all parts (peer metadata was cleared on unsubscribe)"
    );
}

/// Verifies that:
/// - `requests_partial()` and `supports_partial()` return correct values based on peer subscription
///   options.
/// - Options are correctly tracked per peer per topic.
#[test]
fn test_subscription_options_tracking() {
    let topic_hash = TopicHash::from_raw("test-topic");
    let peer1 = PeerId::random();
    let peer2 = PeerId::random();
    let peer3 = PeerId::random();
    let mut state1 = State::default();
    state1.enable_partials_for_topic(topic_hash.clone(), true);
    // Peer1: requests and supports partial
    state1.peer_subscribed(
        &peer1,
        topic_hash.clone(),
        SubscriptionOpts {
            requests_partial: true,
            supports_partial: true,
        },
    );
    // Peer2: only supports partial (doesn't request)
    state1.peer_subscribed(
        &peer2,
        topic_hash.clone(),
        SubscriptionOpts {
            requests_partial: false,
            supports_partial: true,
        },
    );
    // Peer3: only requests partial (doesn't support)
    state1.peer_subscribed(
        &peer3,
        topic_hash.clone(),
        SubscriptionOpts {
            requests_partial: true,
            supports_partial: false,
        },
    );
    // Verify peer1
    assert!(
        state1.requests_partial(&peer1, &topic_hash),
        "Peer1 should request partial"
    );
    assert!(
        state1.supports_partial(&peer1, &topic_hash),
        "Peer1 should support partial"
    );
    // Verify peer2
    assert!(
        !state1.requests_partial(&peer2, &topic_hash),
        "Peer2 should not request partial"
    );
    assert!(
        state1.supports_partial(&peer2, &topic_hash),
        "Peer2 should support partial"
    );
    // Verify peer3
    assert!(
        state1.requests_partial(&peer3, &topic_hash),
        "Peer3 should request partial"
    );
    assert!(
        !state1.supports_partial(&peer3, &topic_hash),
        "Peer3 should not support partial"
    );
    // Verify unknown peer returns false
    let unknown_peer = PeerId::random();
    assert!(
        !state1.requests_partial(&unknown_peer, &topic_hash),
        "Unknown peer should not request partial"
    );
    assert!(
        !state1.supports_partial(&unknown_peer, &topic_hash),
        "Unknown peer should not support partial"
    );
    // Verify unknown topic returns false
    let unknown_topic = TopicHash::from_raw("unknown-topic");
    assert!(
        !state1.requests_partial(&peer1, &unknown_topic),
        "Known peer on unknown topic should not request partial"
    );
    assert!(
        !state1.supports_partial(&peer1, &unknown_topic),
        "Known peer on unknown topic should not support partial"
    );
}

/// Verifies that:
/// - When `partial_action_from_metadata()` fails due to invalid metadata, a `PenalizePeer` action
///   is returned.
/// - This tests the error path when generating a response action from received metadata.
#[test]
fn test_handle_received_penalizes_invalid_action_from_metadata() {
    let topic_hash = TopicHash::from_raw("test-topic");
    let group_id: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
    let peer = PeerId::random();
    let mut state = State::default();
    state.enable_partials_for_topic(topic_hash.clone(), true);
    state.peer_subscribed(
        &peer,
        topic_hash.clone(),
        SubscriptionOpts {
            requests_partial: true,
            supports_partial: true,
        },
    );
    // Publish to cache local partial (so handle_received hits the action_from_metadata path)
    let mut message = Bitmap::new(group_id);
    message.fill_parts(0b11111111);
    let _ = state
        .handle_publish(topic_hash.clone(), message, HashSet::from([peer]))
        .expect("Publish should succeed");
    // Receive a partial with invalid metadata format (2 bytes)
    // This triggers partial_action_from_metadata() which fails
    let invalid_partial = PartialMessage {
        group_id: group_id.to_vec(),
        topic_hash: topic_hash.clone(),
        body: Some(vec![0b11110000]), // Some body to ensure we reach the action path
        metadata: Some(vec![0xFF, 0xFF]), // Invalid: 2 bytes
    };
    let actions = state.handle_received(peer, invalid_partial);
    assert_eq!(actions.len(), 1, "Should return one action");
    assert!(
        matches!(
            &actions[0],
            ReceivedAction::Publish(PublishAction::PenalizePeer { peer_id, .. })
            if *peer_id == peer
        ),
        "Should penalize peer for invalid metadata in action generation"
    );
}

/// Verifies that:
/// - Receiving a metadata-only partial with UNCHANGED metadata returns empty.
/// - This prevents redundant processing when peer re-advertises same state.
#[test]
fn test_metadata_only_update_unchanged_returns_empty() {
    let topic_hash = TopicHash::from_raw("test-topic");
    let group_id: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
    let peer = PeerId::random();
    let mut state = State::default();
    state.enable_partials_for_topic(topic_hash.clone(), true);
    state.peer_subscribed(
        &peer,
        topic_hash.clone(),
        SubscriptionOpts {
            requests_partial: true,
            supports_partial: true,
        },
    );
    // First receive - establishes peer's metadata
    let metadata_only = PartialMessage {
        group_id: group_id.to_vec(),
        topic_hash: topic_hash.clone(),
        body: None,
        metadata: Some(vec![0b00001111]),
    };

    let first_actions = state.handle_received(peer, metadata_only.clone());

    // First receive should emit event (new metadata)
    assert_eq!(
        first_actions.len(),
        1,
        "First receive should have one action"
    );
    assert!(
        matches!(&first_actions[0], ReceivedAction::EmitEvent { .. }),
        "First receive should emit event"
    );
    // Second receive with SAME metadata - should return empty
    let second_actions = state.handle_received(peer, metadata_only);
    assert!(
        second_actions.is_empty(),
        "Should return empty when metadata unchanged and no body"
    );
}

/// Verifies that:
/// - When Node A receives data from Node B, `RemotePartial::metadata` is updated via
///   `update_from_data` to reflect that B knows A now has those parts.
/// - On the next `handle_publish`, no message is sent because B's view of A's metadata
///   (`RemotePartial::metadata`) already matches A's current state.
#[test]
fn test_handle_publish_skips_redundant_update_after_receiving_data() {
    let topic_hash = TopicHash::from_raw("test-topic");
    let group_id: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
    let peer_a = PeerId::random();
    let peer_b = PeerId::random();
    let mut state_a = State::default();
    state_a.enable_partials_for_topic(topic_hash.clone(), true);
    state_a.peer_subscribed(
        &peer_b,
        topic_hash.clone(),
        SubscriptionOpts {
            requests_partial: true,
            supports_partial: true,
        },
    );
    let mut node_a_message = Bitmap::new(group_id);
    node_a_message.fill_parts(0b00000001);
    // Step 1: Node A publishes to Node B
    // This initializes RemotePartial::metadata to 0b00000001
    let actions = state_a
        .handle_publish(
            topic_hash.clone(),
            node_a_message.clone(),
            HashSet::from([peer_b]),
        )
        .expect("Publish should succeed");
    assert_eq!(actions.len(), 1, "Should send one message");
    let PublishAction::SendMessage {
        rpc: RpcOut::PartialMessage(partial_msg),
        ..
    } = &actions[0]
    else {
        panic!("Expected SendMessage with PartialMessage");
    };
    assert_eq!(
        partial_msg.metadata,
        Some(vec![0b00000001]),
        "Should send metadata with part 0"
    );
    assert!(partial_msg.body.is_some(), "Should send body with part 0");
    assert_eq!(
        partial_msg.body.as_ref().unwrap()[0],
        0b00000001,
        "Body should contain part 0"
    );
    // Step 1b: Publish again immediately - should be idempotent
    let actions_repeat = state_a
        .handle_publish(
            topic_hash.clone(),
            node_a_message.clone(),
            HashSet::from([peer_b]),
        )
        .expect("Repeat publish should succeed");
    assert!(
        actions_repeat.is_empty(),
        "Immediate repeat publish should be idempotent (no messages sent)"
    );
    // Step 2: Node A receives parts 1-7 from Node B
    // The body bitmap is 0b11111110 (parts 1-7)
    // This should trigger update_from_data, updating RemotePartial::metadata
    // to 0b00000001 | 0b11111110 = 0b11111111
    let mut node_b_message = Bitmap::new(group_id);
    node_b_message.fill_parts(0b11111110); // B sends parts 1-7
    let action = node_b_message
        .partial_action_from_metadata(peer_a, Some(&[0b00000001])) // B knows A has part 0
        .expect("Should generate action");
    let (body, _) = action.send.expect("Should have data to send");
    let received_partial = PartialMessage {
        group_id: group_id.to_vec(),
        topic_hash: topic_hash.clone(),
        body: Some(body),
        metadata: Some(vec![0b11111111]), // B has all parts
    };
    let received_actions = state_a.handle_received(peer_b, received_partial);
    // Should emit event with the received data and possibly send a response
    // (though A has nothing new to send to B since B has everything)
    assert!(
        received_actions
            .iter()
            .any(|a| matches!(a, ReceivedAction::EmitEvent { .. })),
        "Should emit event with received parts"
    );
    // Step 3: Node A updates its local message to have all parts
    node_a_message.fill_parts(0b11111111);
    // Step 4: Node A publishes again
    // RemotePartial::metadata should now be 0b11111111 (updated via update_from_data)
    // A's current metadata is also 0b11111111
    // metadata.update(0b11111111) should return false (no change)
    // Therefore, NO SendMessage action should be emitted
    let actions = state_a
        .handle_publish(topic_hash.clone(), node_a_message, HashSet::from([peer_b]))
        .expect("Publish should succeed");
    assert!(
        actions.is_empty(),
        "Should NOT send any message - B already knows A has all parts (via update_from_data)"
    );
}

/// Verifies that:
/// - `State::heartbeat` only sends gossip to peers NOT in the mesh or fanout.
/// - Mesh peers are excluded from gossip targets.
/// - Fanout peers are excluded from gossip targets.
/// - Only peers with `supports_partial: true` are eligible for gossip.
#[test]
fn test_heartbeat_excludes_mesh_and_fanout_peers() {
    let topic_hash = TopicHash::from_raw("test-topic");
    let group_id: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];

    // Create 4 peers with different roles:
    let mesh_peer = PeerId::random();
    let fanout_peer = PeerId::random();
    let gossip_peer = PeerId::random();
    // Not in mesh/fanout, but doesn't support partial - should NOT receive
    let no_partial_peer = PeerId::random();
    // Peer that receives the initial publish - should NOT receive gossip
    // because it already has the partial (not because of mesh/fanout)
    let published_peer = PeerId::random();
    let mut state = State::default();

    state.enable_partials_for_topic(topic_hash.clone(), true);

    for peer in &[mesh_peer, fanout_peer, gossip_peer, published_peer] {
        state.peer_subscribed(
            peer,
            topic_hash.clone(),
            SubscriptionOpts {
                requests_partial: true,
                supports_partial: true,
            },
        );
    }

    state.peer_subscribed(
        &no_partial_peer,
        topic_hash.clone(),
        SubscriptionOpts {
            requests_partial: false,
            supports_partial: false,
        },
    );

    // Publish a partial message to publish_peer,
    // but exclude gossip_peer so that it receives it during heartbeat.
    let mut message = Bitmap::new(group_id);
    message.fill_parts(0b11111111);
    let _ = state.handle_publish(topic_hash.clone(), message, HashSet::from([published_peer]));

    let mut mesh = HashMap::new();
    mesh.insert(topic_hash.clone(), BTreeSet::from([mesh_peer]));

    let mut fanout = HashMap::new();
    fanout.insert(topic_hash.clone(), BTreeSet::from([fanout_peer]));

    let actions = state.heartbeat(
        &mesh, &fanout, 10, // gossip_lazy - high enough to pick all eligible peers
        1.0, 100,
    );

    let gossiped_peers: Vec<PeerId> = actions
        .iter()
        .filter_map(|action| {
            if let PublishAction::SendMessage { peer_id, .. } = action {
                Some(*peer_id)
            } else {
                None
            }
        })
        .collect();

    assert!(
        !gossiped_peers.contains(&mesh_peer),
        "Mesh peer should be excluded from heartbeat gossip"
    );

    assert!(
        !gossiped_peers.contains(&fanout_peer),
        "Fanout peer should be excluded from heartbeat gossip"
    );

    assert!(
        !gossiped_peers.contains(&no_partial_peer),
        "Peer without partial support should be excluded from heartbeat gossip"
    );

    assert!(
        gossiped_peers.contains(&gossip_peer),
        "Gossip peer (not in mesh/fanout, supports partial) should receive heartbeat gossip"
    );
}

/// Verifies that during heartbeat gossip:
/// - peers with `requests_partial: true` receive body + metadata.
/// - peers with `requests_partial: false` receive metadata only (no body).
#[test]
fn test_heartbeat_requests_partial_false_gets_metadata_only() {
    let topic_hash = TopicHash::from_raw("test-topic");
    let group_id: [u8; 8] = [9, 8, 7, 6, 5, 4, 3, 2];
    let requests_peer = PeerId::random();
    let metadata_only_peer = PeerId::random();
    let cache_peer = PeerId::random();
    let mut state = State::default();
    state.enable_partials_for_topic(topic_hash.clone(), true);
    // Peer that requests partial data.
    state.peer_subscribed(
        &requests_peer,
        topic_hash.clone(),
        SubscriptionOpts {
            requests_partial: true,
            supports_partial: true,
        },
    );
    // Peer that supports partial but does not request body.
    state.peer_subscribed(
        &metadata_only_peer,
        topic_hash.clone(),
        SubscriptionOpts {
            requests_partial: false,
            supports_partial: true,
        },
    );
    // Peer used to seed local cache via publish.
    state.peer_subscribed(
        &cache_peer,
        topic_hash.clone(),
        SubscriptionOpts {
            requests_partial: true,
            supports_partial: true,
        },
    );
    // Seed local partial cache.
    let mut message = Bitmap::new(group_id);
    message.fill_parts(0b11111111);
    let _ = state
        .handle_publish(topic_hash.clone(), message, HashSet::from([cache_peer]))
        .expect("Publish should succeed");
    // Put cache_peer in mesh so heartbeat gossips only to non-mesh peers.
    let mut mesh = HashMap::new();
    mesh.insert(topic_hash.clone(), BTreeSet::from([cache_peer]));
    let fanout = HashMap::new();
    let actions = state.heartbeat(&mesh, &fanout, 10, 1.0, 100);
    let requests_peer_msg = actions
        .iter()
        .find_map(|action| match action {
            PublishAction::SendMessage {
                peer_id,
                rpc: RpcOut::PartialMessage(pm),
            } if *peer_id == requests_peer => Some(pm),
            _ => None,
        })
        .expect("Peer with requests_partial=true should receive heartbeat partial message");
    assert!(
        requests_peer_msg.body.is_some(),
        "Peer with requests_partial=true should receive body during heartbeat gossip"
    );
    assert!(
        requests_peer_msg.metadata.is_some(),
        "Peer with requests_partial=true should receive metadata during heartbeat gossip"
    );
    let metadata_only_peer_msg = actions
        .iter()
        .find_map(|action| match action {
            PublishAction::SendMessage {
                peer_id,
                rpc: RpcOut::PartialMessage(pm),
            } if *peer_id == metadata_only_peer => Some(pm),
            _ => None,
        })
        .expect("Peer with requests_partial=false should receive heartbeat partial message");
    assert!(
        metadata_only_peer_msg.body.is_none(),
        "Peer with requests_partial=false should NOT receive body during heartbeat gossip"
    );
    assert!(
        metadata_only_peer_msg.metadata.is_some(),
        "Peer with requests_partial=false should receive metadata during heartbeat gossip"
    );
}

/// Verifies that:
/// - `State::heartbeat` limits the number of partial messages sent to each peer.
/// - When `max_metadata_length` is set, only that many messages are gossiped per peer.
#[test]
fn test_heartbeat_max_metadata_length() {
    let topic_hash = TopicHash::from_raw("test-topic");
    let group_id_1: [u8; 8] = [1, 0, 0, 0, 0, 0, 0, 1];
    let group_id_2: [u8; 8] = [2, 0, 0, 0, 0, 0, 0, 2];
    let group_id_3: [u8; 8] = [3, 0, 0, 0, 0, 0, 0, 3];
    let gossip_peer = PeerId::random();
    let cache_peer = PeerId::random(); // Used to cache the messages
    let mut state = State::default();
    state.enable_partials_for_topic(topic_hash.clone(), true);

    for peer in [&gossip_peer, &cache_peer] {
        state.peer_subscribed(
            peer,
            topic_hash.clone(),
            SubscriptionOpts {
                requests_partial: true,
                supports_partial: true,
            },
        );
    }

    // Publish 3 different partial messages (3 different group_ids) to cache_peer
    // This caches them locally in subscription.partial_messages
    let mut message_1 = Bitmap::new(group_id_1);
    message_1.fill_parts(0b11111111);
    let _ = state.handle_publish(topic_hash.clone(), message_1, HashSet::from([cache_peer]));
    let mut message_2 = Bitmap::new(group_id_2);
    message_2.fill_parts(0b11111111);
    let _ = state.handle_publish(topic_hash.clone(), message_2, HashSet::from([cache_peer]));
    let mut message_3 = Bitmap::new(group_id_3);
    message_3.fill_parts(0b11111111);
    let _ = state.handle_publish(topic_hash.clone(), message_3, HashSet::from([cache_peer]));
    // Run heartbeat with max_metadata_length = 2
    let mut mesh = HashMap::new();
    // Add topic to the mesh, required because heartbeat iterates
    // all the topics in mesh and fanout.
    mesh.insert(topic_hash, Default::default());
    let fanout = HashMap::new();
    let actions = state.heartbeat(
        &mesh, &fanout, 10, // gossip_lazy - high enough to pick gossip_peer
        1.0, 2, // max_metadata_length - limit to 2 messages per peer
    );

    let gossip_messages: Vec<_> = actions
        .iter()
        .filter_map(|action| {
            if let PublishAction::SendMessage { peer_id, rpc } = action
                && *peer_id == gossip_peer
                && let RpcOut::PartialMessage(pm) = rpc
            {
                return Some(pm.group_id.clone());
            }
            None
        })
        .collect();
    // Should only have 2 messages due to max_metadata_length limit
    assert_eq!(
        gossip_messages.len(),
        2,
        "Should only gossip max_metadata_length (2) messages to peer, got {}",
        gossip_messages.len()
    );

    // Verify all messages are for different group_ids
    let unique_group_ids: HashSet<_> = gossip_messages.iter().collect();
    assert_eq!(
        unique_group_ids.len(),
        2,
        "All gossiped messages should have different group_ids"
    );
}

/// Verifies that:
/// - Two nodes exchange partial messages via the Behaviour API.
/// - Node1 publishes even parts (0b01010101) and receives odd parts from Node2.
/// - Event::Partial is emitted when receiving partial messages.
#[test]
fn test_partial_messages_two_node_exchange() {
    let group_id: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
    let (mut gs1, peers, mut queues, topics) = DefaultBehaviourTestBuilder::default()
        .peer_no(1)
        .topics(vec!["test-partial".into()])
        .to_subscribe(true)
        .peer_kind(PeerKind::Gossipsubv1_3)
        .requests_partial(true)
        .supports_partial(true)
        .create_network();
    let peer2 = peers[0];
    let topic_hash = topics[0].clone();
    // Node1 has even parts
    let mut node1_message = Bitmap::new(group_id);
    node1_message.fill_parts(0b01010101);
    // Node1 publishes its partial
    gs1.publish_partial(topic_hash.clone(), node1_message.clone())
        .expect("Publish should succeed");
    // Check that node1 sent a partial message to peer2
    // Note: Queue may also contain Subscribe messages from setup, so we search for PartialMessage
    let mut receiver_queue = queues.remove(&peer2).unwrap();
    let mut partial_msg1 = None;
    while !receiver_queue.is_empty() {
        if let Some(RpcOut::PartialMessage(pm)) = receiver_queue.try_pop() {
            partial_msg1 = Some(pm);
            break;
        }
    }
    let partial_msg1 = partial_msg1.expect("Should have sent PartialMessage");
    assert!(partial_msg1.body.is_some());
    assert_eq!(partial_msg1.body.as_ref().unwrap()[0], 0b01010101);
    gs1.events.clear();
    // Node2 has odd parts
    let mut node2_message = Bitmap::new(group_id);
    node2_message.fill_parts(0b10101010);
    // Get the encoded body that node2 would send to a peer with no parts
    let action = node2_message
        .partial_action_from_metadata(peer2, Some(&[0x00]))
        .unwrap();
    let (body, _) = action.send.expect("Should have data to send");
    // Create the partial message that node2 would send
    let node2_partial = PartialMessage {
        group_id: group_id.to_vec(),
        topic_hash: topic_hash.clone(),
        body: Some(body),
        metadata: Some(vec![0b10101010]),
    };
    gs1.on_connection_handler_event(
        peer2,
        ConnectionId::new_unchecked(0),
        HandlerEvent::Message {
            rpc: RpcIn {
                messages: vec![],
                subscriptions: vec![],
                control_msgs: vec![],
                partial_message: Some(node2_partial),
            },
            invalid_messages: vec![],
        },
    );
    let partial_event = gs1
        .events
        .iter()
        .find(|e| matches!(e, ToSwarm::GenerateEvent(Event::Partial { .. })));
    assert!(partial_event.is_some(), "Should emit Event::Partial");
    // Extract and verify the event
    let ToSwarm::GenerateEvent(Event::Partial {
        topic_hash: recv_topic,
        peer_id: recv_peer,
        group_id: recv_group,
        message: recv_body,
        metadata: recv_metadata,
    }) = partial_event.unwrap()
    else {
        panic!("Expected Event::Partial");
    };
    assert_eq!(*recv_topic, topic_hash);
    assert_eq!(*recv_peer, peer2);
    assert_eq!(*recv_group, group_id.to_vec());
    assert_eq!(*recv_metadata, Some(vec![0b10101010]));
    assert!(recv_body.is_some());
    assert_eq!(recv_body.as_ref().unwrap()[0], 0b10101010);
}

/// Verifies that a peer subscribed without partial-message support still sends
/// full publish messages to peers that request and support partial messages.
#[test]
fn test_full_publish_to_partial_peer_when_local_does_not_support_partial() {
    let (mut gs, _, _, topics) = DefaultBehaviourTestBuilder::default()
        .peer_no(0)
        .topics(vec!["test-partial".into()])
        .to_subscribe(true)
        .create_network();

    let topic_hash = topics[0].clone();
    let (_peer, mut queue) = add_peer_with_addr_and_kind(
        &mut gs,
        slice::from_ref(&topic_hash),
        false,
        false,
        Multiaddr::empty(),
        Some(PeerKind::Gossipsubv1_3),
        true, // requests_partial
        true, // supports_partial
    );

    let publish_data = vec![1, 2, 3, 4];
    gs.publish(topic_hash.clone(), publish_data.clone())
        .expect("Full publish to partial peer should succeed");

    let mut published = None;
    while !queue.is_empty() {
        if let Some(RpcOut::Publish { message, .. }) = queue.try_pop() {
            published = Some(message);
            break;
        }
    }

    let published = published.expect("Partial peer should receive a full publish message");
    assert_eq!(published.topic, topic_hash);
    assert_eq!(published.data, publish_data);
}

/// Verifies that:
/// - Partial messages are only sent to peers with `supports_partial: true`.
/// - Peers with `supports_partial: false` are filtered out from `publish_partial`.
#[test]
fn test_partial_subscription_options_respected() {
    let group_id: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];

    let (mut gs, _, _, topics) = DefaultBehaviourTestBuilder::default()
        .peer_no(0)
        .topics(vec!["test-partial".into()])
        .to_subscribe(true)
        .requests_partial(true)
        .supports_partial(true)
        .create_network();

    let topic_hash = topics[0].clone();

    // 2. Add peer1 with supports_partial: true
    let (_peer1, queue1) = add_peer_with_addr_and_kind(
        &mut gs,
        slice::from_ref(&topic_hash),
        false,
        false,
        Multiaddr::empty(),
        Some(PeerKind::Gossipsubv1_3),
        true, // requests_partial
        true, // supports_partial
    );

    // 3. Add peer2 with supports_partial: false
    let (_peer2, queue2) = add_peer_with_addr_and_kind(
        &mut gs,
        slice::from_ref(&topic_hash),
        false, // outbound
        false, // explicit
        Multiaddr::empty(),
        Some(PeerKind::Gossipsubv1_3),
        false, // requests_partial
        false, // supports_partial
    );

    // 4. Publish a partial message
    let mut message = Bitmap::new(group_id);
    message.fill_parts(0b11111111);
    gs.publish_partial(topic_hash, message)
        .expect("Publish should succeed");

    // 5. Verify peer1 received a PartialMessage
    let mut receiver_queue1 = queue1;
    let mut peer1_received_partial = false;
    while !receiver_queue1.is_empty() {
        if let Some(RpcOut::PartialMessage(_)) = receiver_queue1.try_pop() {
            peer1_received_partial = true;
            break;
        }
    }
    assert!(
        peer1_received_partial,
        "Peer with supports_partial=true should receive PartialMessage"
    );

    // 6. Verify peer2 did NOT receive a PartialMessage
    let mut receiver_queue2 = queue2;
    let mut peer2_received_partial = false;
    while !receiver_queue2.is_empty() {
        if let Some(RpcOut::PartialMessage(_)) = receiver_queue2.try_pop() {
            peer2_received_partial = true;
            break;
        }
    }
    assert!(
        !peer2_received_partial,
        "Peer with supports_partial=false should NOT receive PartialMessage"
    );
}

/// Verifies that:
/// - A peer with `supports_partial: true` but `requests_partial: false` receives a PartialMessage.
/// - The PartialMessage contains metadata but NO body.
/// - A peer with both `supports_partial: true` and `requests_partial: true` receives body AND
///   metadata.
#[test]
fn test_partial_requests_partial_metadata_only() {
    let group_id: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
    let (mut gs, _, _, topics) = DefaultBehaviourTestBuilder::default()
        .peer_no(0)
        .topics(vec!["test-partial".into()])
        .to_subscribe(true)
        .requests_partial(true)
        .supports_partial(true)
        .create_network();
    let topic_hash = topics[0].clone();
    // Add peer1 with requests_partial: true, supports_partial: true
    let (_peer1, queue1) = add_peer_with_addr_and_kind(
        &mut gs,
        slice::from_ref(&topic_hash),
        false,
        false,
        Multiaddr::empty(),
        Some(PeerKind::Gossipsubv1_3),
        true, // requests_partial
        true, // supports_partial
    );
    // Add peer2 with requests_partial: false, supports_partial: true
    let (_peer2, queue2) = add_peer_with_addr_and_kind(
        &mut gs,
        slice::from_ref(&topic_hash),
        false,
        false,
        Multiaddr::empty(),
        Some(PeerKind::Gossipsubv1_3),
        false, // requests_partial
        true,  // supports_partial
    );
    // Publish a partial message with full data
    let mut message = Bitmap::new(group_id);
    message.fill_parts(0b11111111);
    gs.publish_partial(topic_hash.clone(), message)
        .expect("Publish should succeed");
    // Verify peer1 received a PartialMessage WITH body
    let mut receiver_queue1 = queue1;
    let mut peer1_partial = None;
    while !receiver_queue1.is_empty() {
        if let Some(RpcOut::PartialMessage(pm)) = receiver_queue1.try_pop() {
            peer1_partial = Some(pm);
            break;
        }
    }
    let peer1_partial = peer1_partial.expect("Peer1 should receive PartialMessage");
    assert!(
        peer1_partial.body.is_some(),
        "Peer with requests_partial=true should receive body"
    );
    assert!(
        peer1_partial.metadata.is_some(),
        "Peer with requests_partial=true should receive metadata"
    );
    // Verify peer2 received a PartialMessage WITHOUT body (metadata only)
    let mut receiver_queue2 = queue2;
    let mut peer2_partial = None;
    while !receiver_queue2.is_empty() {
        if let Some(RpcOut::PartialMessage(pm)) = receiver_queue2.try_pop() {
            peer2_partial = Some(pm);
            break;
        }
    }
    let peer2_partial = peer2_partial.expect("Peer2 should receive PartialMessage");
    assert!(
        peer2_partial.body.is_none(),
        "Peer with requests_partial=false should NOT receive body"
    );
    assert!(
        peer2_partial.metadata.is_some(),
        "Peer with requests_partial=false should still receive metadata"
    );
}

/// Verifies that:
/// - When receiving a partial message with complementary data, `Event::Partial` is emitted.
/// - If peer metadata already indicates the remote has our parts, no redundant response
///   `PartialMessage` is sent.
#[test]
fn test_partial_messages_no_redundant_response_on_receive() {
    let group_id: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
    let (mut gs, peers, mut queues, topics) = DefaultBehaviourTestBuilder::default()
        .peer_no(1)
        .topics(vec!["test-partial".into()])
        .to_subscribe(true)
        .peer_kind(PeerKind::Gossipsubv1_3)
        .requests_partial(true)
        .supports_partial(true)
        .create_network();
    let peer = peers[0];
    let topic_hash = topics[0].clone();
    // Local node publishes even parts (0b01010101) - caches them locally
    let mut local_message = Bitmap::new(group_id);
    local_message.fill_parts(0b01010101);
    gs.publish_partial(topic_hash.clone(), local_message.clone())
        .expect("Publish should succeed");
    // Drain the queue to clear the initial publish message
    let mut receiver_queue = queues.remove(&peer).unwrap();
    while !receiver_queue.is_empty() {
        let _ = receiver_queue.try_pop();
    }
    queues.insert(peer, receiver_queue);
    gs.events.clear();
    // Create the partial message from peer with odd parts (0b10101010)
    let mut peer_message = Bitmap::new(group_id);
    peer_message.fill_parts(0b10101010);
    let action = peer_message
        .partial_action_from_metadata(peer, Some(&[0b01010101])) // peer knows we have even parts
        .unwrap();
    let (body, _) = action.send.expect("Should have data to send");
    let peer_partial = PartialMessage {
        group_id: group_id.to_vec(),
        topic_hash: topic_hash.clone(),
        body: Some(body),
        metadata: Some(vec![0b10101010]),
    };
    // Deliver via on_connection_handler_event
    gs.on_connection_handler_event(
        peer,
        ConnectionId::new_unchecked(0),
        HandlerEvent::Message {
            rpc: RpcIn {
                messages: vec![],
                subscriptions: vec![],
                control_msgs: vec![],
                partial_message: Some(peer_partial),
            },
            invalid_messages: vec![],
        },
    );
    // Verify Event::Partial was emitted with received odd parts
    let partial_event = gs
        .events
        .iter()
        .find(|e| matches!(e, ToSwarm::GenerateEvent(Event::Partial { .. })));
    assert!(partial_event.is_some(), "Should emit Event::Partial");
    let ToSwarm::GenerateEvent(Event::Partial {
        message: recv_body,
        metadata: recv_metadata,
        ..
    }) = partial_event.unwrap()
    else {
        panic!("Expected Event::Partial");
    };
    assert!(recv_body.is_some(), "Should have received body");
    assert_eq!(
        recv_body.as_ref().unwrap()[0],
        0b10101010,
        "Should receive odd parts from peer"
    );
    assert_eq!(*recv_metadata, Some(vec![0b10101010]));
    // Verify no response PartialMessage is sent back, because peer metadata already
    // indicates the remote knows we have even parts.
    let mut receiver_queue = queues.remove(&peer).unwrap();
    let mut response_partial = None;
    while !receiver_queue.is_empty() {
        if let Some(RpcOut::PartialMessage(pm)) = receiver_queue.try_pop() {
            response_partial = Some(pm);
            break;
        }
    }
    assert!(
        response_partial.is_none(),
        "Should not send redundant response PartialMessage"
    );
}

/// Verifies that:
/// - Peers with `requestsPartial=true` do NOT receive IHAVE messages during gossip.
/// - Peers with `requestsPartial=false` still receive IHAVE messages normally.
/// - This implements the spec: "When Gossiping, a node that supports partial messages SHOULD NOT
///   send an IHAVE to a peer that requested partial messages."
#[test]
fn test_ihave_not_sent_to_partial_peers() {
    let config = ConfigBuilder::default()
        .validation_mode(ValidationMode::None)
        .build()
        .unwrap();
    // Create network with mesh filled with peers
    let (mut gs, peers, mut queues, topics) = DefaultBehaviourTestBuilder::default()
        .peer_no(config.mesh_n_high())
        .topics(vec!["test-topic".into()])
        .to_subscribe(true)
        .gs_config(config)
        .create_network();
    // Graft all initial peers to fill the mesh
    for peer in &peers {
        gs.handle_graft(peer, topics.clone());
    }
    let topic_hash = &topics[0];
    // Add partial_peer outside mesh (requestsPartial=true, supportsPartial=true)
    // This peer should NOT receive IHAVE - they get partial message metadata instead
    let (partial_peer, partial_queue) = add_peer_with_addr_and_kind(
        &mut gs,
        slice::from_ref(topic_hash),
        false,
        false,
        Multiaddr::empty(),
        Some(PeerKind::Gossipsubv1_3),
        true, // requests_partial
        true, // supports_partial
    );
    queues.insert(partial_peer, partial_queue);
    // Add normal_peer outside mesh (requestsPartial=false, supportsPartial=false)
    // This peer SHOULD receive IHAVE as normal
    let (normal_peer, normal_queue) = add_peer_with_addr_and_kind(
        &mut gs,
        slice::from_ref(topic_hash),
        false,
        false,
        Multiaddr::empty(),
        Some(PeerKind::Gossipsubv1_3),
        false, // requests_partial
        false, // supports_partial
    );
    queues.insert(normal_peer, normal_queue);
    // Receive messages to populate the mcache
    let mut seq = 0;
    for _ in 0..10 {
        gs.handle_received_message(random_message(&mut seq, &topics), &PeerId::random());
    }
    // Emit gossip (sends IHAVE to non-mesh peers)
    gs.emit_gossip();
    // Count IHAVE messages sent to each peer
    let mut partial_peer_ihave_count = 0;
    let mut normal_peer_ihave_count = 0;
    let (_, _) = count_control_msgs(queues, |peer_id, rpc| {
        if let RpcOut::IHave(IHave { .. }) = rpc {
            if *peer_id == partial_peer {
                partial_peer_ihave_count += 1;
            } else if *peer_id == normal_peer {
                normal_peer_ihave_count += 1;
            }
            true
        } else {
            false
        }
    });
    assert_eq!(
        partial_peer_ihave_count, 0,
        "Peer with requestsPartial=true should NOT receive IHAVE messages"
    );
    assert!(
        normal_peer_ihave_count > 0,
        "Peer with requestsPartial=false should receive IHAVE messages"
    );
}

/// Verifies that:
/// - Republishing a partial that adds new parts is not stale and is published normally.
/// - Republishing a partial whose parts are a subset of the cached one adds nothing new, so it is
///   detected as stale: `handle_publish` returns no actions.
/// - A stale republish does NOT overwrite the cached partial: a peer that subsequently requests the
///   message is served the full cached partial, not the stale subset.
#[test]
fn test_handle_publish_skips_stale_partial() {
    let topic_hash = TopicHash::from_raw("test-topic");
    let group_id: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
    let peer = PeerId::random();
    let requester = PeerId::random();
    let mut state = State::default();
    state.enable_partials_for_topic(topic_hash.clone(), true);
    for p in [&peer, &requester] {
        state.peer_subscribed(
            p,
            topic_hash.clone(),
            SubscriptionOpts {
                requests_partial: true,
                supports_partial: true,
            },
        );
    }

    // Publish a partial holding the lower four parts. This caches it locally.
    let mut message = Bitmap::new(group_id);
    message.fill_parts(0b00001111);
    let actions = state
        .handle_publish(topic_hash.clone(), message, HashSet::from([peer]))
        .expect("Publish should succeed");
    assert_eq!(actions.len(), 1, "Initial publish should send one message");

    // Republish a partial that adds the upper four parts. Not stale, should be sent.
    let mut superset = Bitmap::new(group_id);
    superset.fill_parts(0b11111111);
    let actions = state
        .handle_publish(topic_hash.clone(), superset, HashSet::from([peer]))
        .expect("Publish should succeed");
    assert_eq!(
        actions.len(),
        1,
        "Republishing a partial with new parts should not be considered stale"
    );

    // Republish a partial that is a strict subset of what was already published.
    // It adds nothing new, so it is stale: no actions are returned.
    let mut stale = Bitmap::new(group_id);
    stale.fill_parts(0b00000011);
    let actions = state
        .handle_publish(topic_hash.clone(), stale, HashSet::from([peer]))
        .expect("Publish should succeed");
    assert!(
        actions.is_empty(),
        "Republishing a stale partial (subset of cached parts) should produce no actions"
    );

    // A fresh peer announces it has no parts. We should respond from the cached partial.
    // If the stale republish had overwritten the cache, the response would only carry
    // 0b00000011; instead it must carry the full 0b11111111 that is still cached.
    let request = PartialMessage {
        group_id: group_id.to_vec(),
        topic_hash: topic_hash.clone(),
        body: None,
        metadata: Some(vec![0b00000000]),
    };
    let mut actions = state.handle_received(requester, request);
    assert_eq!(actions.len(), 1, "Should respond with the cached partial");
    let ReceivedAction::Publish(PublishAction::SendMessage {
        peer_id,
        rpc: RpcOut::PartialMessage(response),
    }) = actions.remove(0)
    else {
        panic!("Expected a Publish(SendMessage) response");
    };
    assert_eq!(peer_id, requester);
    assert_eq!(
        response.metadata,
        Some(vec![0b11111111]),
        "A stale republish must not overwrite the cached partial"
    );
    assert_eq!(
        response.body.expect("Response should carry a body")[0],
        0b11111111,
        "Response should serve all cached parts, not the stale subset"
    );
}

/// Verifies that the answer to parts metadata carries no data for a peer that supports partial
/// messages on the topic without requesting them.
#[test]
fn test_no_partial_data_in_answer_to_peer_that_does_not_request_partial() {
    let group_id: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
    let (mut gs, _, _, topics) = DefaultBehaviourTestBuilder::default()
        .peer_no(0)
        .topics(vec!["test-partial".into()])
        .to_subscribe(true)
        .requests_partial(true)
        .supports_partial(true)
        .create_network();
    let topic_hash = topics[0].clone();
    let (peer, mut queue) = add_peer_with_addr_and_kind(
        &mut gs,
        slice::from_ref(&topic_hash),
        false,
        false,
        Multiaddr::empty(),
        Some(PeerKind::Gossipsubv1_3),
        false, // requests_partial
        true,  // supports_partial
    );

    let mut message = Bitmap::new(group_id);
    message.fill_parts(0b00001111);
    gs.publish_partial(topic_hash.clone(), message).unwrap();
    // the peer tells us that it has the other four parts
    gs.on_connection_handler_event(
        peer,
        ConnectionId::new_unchecked(0),
        HandlerEvent::Message {
            rpc: RpcIn {
                messages: vec![],
                subscriptions: vec![],
                control_msgs: vec![],
                partial_message: Some(PartialMessage {
                    topic_hash,
                    group_id: group_id.to_vec(),
                    body: None,
                    metadata: Some(vec![0b11110000]),
                }),
            },
            invalid_messages: vec![],
        },
    );

    while let Some(rpc) = queue.try_pop() {
        if let RpcOut::PartialMessage(partial) = rpc {
            assert!(
                partial.body.is_none(),
                "data for a peer that did not request it"
            );
        }
    }
}
