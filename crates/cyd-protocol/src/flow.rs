//! Dual-lane credit-window flow control and priority scheduling.
//!
//! Protects both USB-Serial-JTAG (where the IDF RX ring buffer drops bytes on overrun)
//! and Wi-Fi WebSocket pipelines with separate Control (`lane = 0`) and Bulk (`lane = 1`)
//! credit counters and strict control-over-bulk priority scheduling so bulk scene/asset/OTA
//! uploads can never starve input events, acks, or keepalives.

use std::collections::VecDeque;

use thiserror::Error;

use crate::types::{CreditGrant, Envelope, Lane, MsgType};

/// Default maximum consecutive regular Control frames sent while Bulk is also ready
/// before yielding one slot to Bulk to prevent indefinite bulk starvation.
pub const DEFAULT_MAX_CONTROL_BURST: u32 = 8;

/// Errors produced by flow-control operations.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum FlowError {
    /// Outbound lane has zero available credits.
    #[error("no outbound credits available for lane {lane:?}")]
    NoCredits { lane: Lane },

    /// Outbound priority queue for the given lane is at capacity.
    #[error("outbound queue full for lane {lane:?} (capacity {capacity})")]
    QueueFull { lane: Lane, capacity: usize },

    /// Invalid configuration (e.g. zero threshold or max < initial).
    #[error("invalid flow control configuration: {0}")]
    InvalidConfig(&'static str),
}

/// Configuration for [`CreditWindow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlowConfig {
    /// Initial outbound credits granted by peer for Control lane.
    pub initial_control_credits: u32,
    /// Initial outbound credits granted by peer for Bulk lane.
    pub initial_bulk_credits: u32,
    /// Upper clamp for outbound Control credits (guards against peer grant overflow).
    pub max_control_credits: u32,
    /// Upper clamp for outbound Bulk credits.
    pub max_bulk_credits: u32,
    /// Number of processed inbound Control frames before emitting a [`CreditGrant`].
    pub control_grant_threshold: u32,
    /// Number of processed inbound Bulk frames before emitting a [`CreditGrant`].
    pub bulk_grant_threshold: u32,
}

impl Default for FlowConfig {
    fn default() -> Self {
        Self {
            initial_control_credits: 16,
            initial_bulk_credits: 4,
            max_control_credits: 64,
            max_bulk_credits: 32,
            control_grant_threshold: 4,
            bulk_grant_threshold: 2,
        }
    }
}

impl FlowConfig {
    /// Validate configuration invariants.
    pub const fn validate(self) -> Result<(), FlowError> {
        if self.max_control_credits == 0 || self.max_bulk_credits == 0 {
            return Err(FlowError::InvalidConfig("max credits must be > 0"));
        }
        if self.control_grant_threshold == 0 || self.bulk_grant_threshold == 0 {
            return Err(FlowError::InvalidConfig("grant threshold must be > 0"));
        }
        if self.initial_control_credits > self.max_control_credits
            || self.initial_bulk_credits > self.max_bulk_credits
        {
            return Err(FlowError::InvalidConfig(
                "initial credits cannot exceed max credits",
            ));
        }
        if self.control_grant_threshold > self.max_control_credits
            || self.bulk_grant_threshold > self.max_bulk_credits
        {
            return Err(FlowError::InvalidConfig(
                "grant threshold cannot exceed max credits",
            ));
        }
        Ok(())
    }
}

/// Dual-lane credit-window state machine tracking outbound send credits and
/// inbound replenishment grants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreditWindow {
    config: FlowConfig,
    outbound_control: u32,
    outbound_bulk: u32,
    inbound_control_consumed: u32,
    inbound_bulk_consumed: u32,
}

impl CreditWindow {
    /// Create a new [`CreditWindow`] from a validated [`FlowConfig`].
    pub const fn new(config: FlowConfig) -> Result<Self, FlowError> {
        if let Err(err) = config.validate() {
            return Err(err);
        }
        Ok(Self {
            config,
            outbound_control: config.initial_control_credits,
            outbound_bulk: config.initial_bulk_credits,
            inbound_control_consumed: 0,
            inbound_bulk_consumed: 0,
        })
    }

    /// Update outbound initial credits after receiving `HelloAck`.
    pub fn apply_peer_initial_credits(&mut self, control: u32, bulk: u32) {
        self.outbound_control = control.min(self.config.max_control_credits);
        self.outbound_bulk = bulk.min(self.config.max_bulk_credits);
    }

    /// Return current available outbound credits for `lane`.
    #[must_use]
    pub const fn outbound_credits(&self, lane: Lane) -> u32 {
        match lane {
            Lane::Control => self.outbound_control,
            Lane::Bulk => self.outbound_bulk,
        }
    }

    /// Return whether at least 1 outbound credit is available on `lane`.
    #[must_use]
    pub const fn can_send(&self, lane: Lane) -> bool {
        self.outbound_credits(lane) > 0
    }

    /// Consume 1 outbound credit for `lane`, failing with [`FlowError::NoCredits`] if exhausted.
    pub fn try_consume_outbound(&mut self, lane: Lane) -> Result<(), FlowError> {
        let counter = match lane {
            Lane::Control => &mut self.outbound_control,
            Lane::Bulk => &mut self.outbound_bulk,
        };
        if *counter == 0 {
            return Err(FlowError::NoCredits { lane });
        }
        *counter -= 1;
        Ok(())
    }

    /// Apply a [`CreditGrant`] received from the peer, clamped to the lane's configured max.
    ///
    /// Returns the updated outbound credit balance for that lane.
    pub fn on_credit_grant(&mut self, grant: CreditGrant) -> u32 {
        match grant.lane {
            Lane::Control => {
                self.outbound_control = self
                    .outbound_control
                    .saturating_add(grant.credits)
                    .min(self.config.max_control_credits);
                self.outbound_control
            }
            Lane::Bulk => {
                self.outbound_bulk = self
                    .outbound_bulk
                    .saturating_add(grant.credits)
                    .min(self.config.max_bulk_credits);
                self.outbound_bulk
            }
        }
    }

    /// Record one processed inbound message, skipping credit-exempt control meta-frames
    /// (such as `CreditGrant` and `ReleaseAll`) so exempt traffic cannot cause credit inflation.
    pub fn on_inbound_msg(&mut self, msg_type: MsgType) -> Option<CreditGrant> {
        if msg_type.is_credit_exempt() {
            return None;
        }
        self.on_inbound_processed(msg_type.lane())
    }

    /// Record one processed inbound frame on `lane`.
    ///
    /// When consumed frames reach the lane's grant threshold, resets the counter
    /// and returns `Some(CreditGrant)` to transmit back to the peer.
    pub fn on_inbound_processed(&mut self, lane: Lane) -> Option<CreditGrant> {
        let (consumed, threshold) = match lane {
            Lane::Control => (
                &mut self.inbound_control_consumed,
                self.config.control_grant_threshold,
            ),
            Lane::Bulk => (
                &mut self.inbound_bulk_consumed,
                self.config.bulk_grant_threshold,
            ),
        };
        *consumed = consumed.saturating_add(1);
        if *consumed >= threshold {
            let credits = *consumed;
            *consumed = 0;
            Some(CreditGrant { lane, credits })
        } else {
            None
        }
    }

    /// Flush any pending ungranted inbound credits on `lane` immediately.
    pub fn flush_inbound_grant(&mut self, lane: Lane) -> Option<CreditGrant> {
        let consumed = match lane {
            Lane::Control => &mut self.inbound_control_consumed,
            Lane::Bulk => &mut self.inbound_bulk_consumed,
        };
        if *consumed > 0 {
            let credits = *consumed;
            *consumed = 0;
            Some(CreditGrant { lane, credits })
        } else {
            None
        }
    }
}

/// Bounded dual-lane priority scheduler pairing separate Control and Bulk queues
/// with a [`CreditWindow`].
///
/// Scheduling order:
/// 1. Credit-exempt control frames (`CreditGrant`, `Ping`, `Pong`, `ReleaseAll`, `Hello`,
///    `HelloAck`, `AuthChallenge`, `AuthResponse`, `Superseded`, `Error`, `ProvisionNetAck`)
///    always go first without requiring outbound credits.
/// 2. Regular Control lane frames whenever `Control` credits > 0, up to
///    `max_control_burst` consecutive sends while Bulk is also ready (prevents
///    indefinite bulk starvation under sustained 30-60 Hz control traffic).
/// 3. Bulk lane frames whenever `Bulk` credits > 0 and either Control is idle/blocked
///    or the consecutive control burst limit has been reached.
#[derive(Debug, Clone)]
pub struct PriorityScheduler<T> {
    exempt_control: VecDeque<T>,
    control: VecDeque<T>,
    bulk: VecDeque<T>,
    control_capacity: usize,
    bulk_capacity: usize,
    max_control_burst: u32,
    consecutive_control_sends: u32,
}

impl<T> PriorityScheduler<T> {
    /// Create a new bounded priority scheduler with explicit per-lane capacities
    /// and [`DEFAULT_MAX_CONTROL_BURST`] (8).
    #[must_use]
    pub fn new(control_capacity: usize, bulk_capacity: usize) -> Self {
        Self::with_max_control_burst(control_capacity, bulk_capacity, DEFAULT_MAX_CONTROL_BURST)
    }

    /// Create a new bounded priority scheduler with an explicit consecutive-control
    /// burst limit (clamped to `>= 1`).
    #[must_use]
    pub fn with_max_control_burst(
        control_capacity: usize,
        bulk_capacity: usize,
        max_control_burst: u32,
    ) -> Self {
        Self {
            exempt_control: VecDeque::with_capacity(control_capacity.min(16)),
            control: VecDeque::with_capacity(control_capacity.min(64)),
            bulk: VecDeque::with_capacity(bulk_capacity.min(64)),
            control_capacity,
            bulk_capacity,
            max_control_burst: max_control_burst.max(1),
            consecutive_control_sends: 0,
        }
    }

    /// Enqueue a credit-exempt control frame (e.g. `CreditGrant`, `Superseded`).
    pub fn enqueue_exempt(&mut self, item: T) -> Result<(), FlowError> {
        if self.exempt_control.len() >= self.control_capacity {
            return Err(FlowError::QueueFull {
                lane: Lane::Control,
                capacity: self.control_capacity,
            });
        }
        self.exempt_control.push_back(item);
        Ok(())
    }

    /// Enqueue an item on the given [`Lane`].
    pub fn enqueue(&mut self, lane: Lane, item: T) -> Result<(), FlowError> {
        let (queue, capacity) = match lane {
            Lane::Control => (&mut self.control, self.control_capacity),
            Lane::Bulk => (&mut self.bulk, self.bulk_capacity),
        };
        if queue.len() >= capacity {
            return Err(FlowError::QueueFull { lane, capacity });
        }
        queue.push_back(item);
        Ok(())
    }

    /// Pop the next sendable frame according to bounded Control-over-Bulk priority,
    /// consuming 1 credit from `credits` when applicable.
    pub fn pop_next_sendable(&mut self, credits: &mut CreditWindow) -> Option<(Lane, T)> {
        if let Some(item) = self.exempt_control.pop_front() {
            return Some((Lane::Control, item));
        }

        let control_ready = !self.control.is_empty() && credits.can_send(Lane::Control);
        let bulk_ready = !self.bulk.is_empty() && credits.can_send(Lane::Bulk);

        if control_ready && bulk_ready {
            if self.consecutive_control_sends >= self.max_control_burst {
                let _ = credits.try_consume_outbound(Lane::Bulk);
                self.consecutive_control_sends = 0;
                return self.bulk.pop_front().map(|item| (Lane::Bulk, item));
            }
            let _ = credits.try_consume_outbound(Lane::Control);
            self.consecutive_control_sends = self.consecutive_control_sends.saturating_add(1);
            return self.control.pop_front().map(|item| (Lane::Control, item));
        }

        if control_ready {
            let _ = credits.try_consume_outbound(Lane::Control);
            self.consecutive_control_sends = 0;
            return self.control.pop_front().map(|item| (Lane::Control, item));
        }

        if bulk_ready {
            let _ = credits.try_consume_outbound(Lane::Bulk);
            self.consecutive_control_sends = 0;
            return self.bulk.pop_front().map(|item| (Lane::Bulk, item));
        }

        None
    }

    /// Number of queued items waiting on `lane` (excluding exempt frames for Bulk).
    #[must_use]
    pub fn pending_len(&self, lane: Lane) -> usize {
        match lane {
            Lane::Control => self.exempt_control.len() + self.control.len(),
            Lane::Bulk => self.bulk.len(),
        }
    }

    /// Total queued items across all queues.
    #[must_use]
    pub fn total_pending(&self) -> usize {
        self.exempt_control.len() + self.control.len() + self.bulk.len()
    }

    /// Clear all queued frames (e.g. on transport disconnect/reset).
    pub fn clear(&mut self) {
        self.exempt_control.clear();
        self.control.clear();
        self.bulk.clear();
        self.consecutive_control_sends = 0;
    }

    /// Retain only regular Control-lane frames matching `predicate`, leaving exempt and Bulk queues untouched.
    pub fn retain_control<F>(&mut self, predicate: F)
    where
        F: FnMut(&T) -> bool,
    {
        self.control.retain(predicate);
    }

    /// Retain only Bulk-lane frames matching `predicate`, leaving Control-lane queues untouched.
    pub fn retain_bulk<F>(&mut self, predicate: F)
    where
        F: FnMut(&T) -> bool,
    {
        self.bulk.retain(predicate);
    }
}

impl PriorityScheduler<Envelope> {
    /// Convenience method that automatically routes an [`Envelope`] to the exempt,
    /// Control, or Bulk queue based on [`Envelope::msg_type`].
    pub fn enqueue_envelope(&mut self, env: Envelope) -> Result<(), FlowError> {
        let msg_type = env.msg_type();
        if msg_type.is_credit_exempt() {
            self.enqueue_exempt(env)
        } else {
            self.enqueue(msg_type.lane(), env)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AssetPutChunk, Payload, PingPong, ReleaseAll, ReleaseReason, Toast};

    #[test]
    fn control_strictly_preempts_bulk_and_never_starves() {
        let mut credits = CreditWindow::new(FlowConfig {
            initial_control_credits: 4,
            initial_bulk_credits: 2,
            ..FlowConfig::default()
        })
        .expect("valid config");

        let mut sched = PriorityScheduler::new(16, 16);

        // Flood bulk queue first
        for i in 0..5u32 {
            sched
                .enqueue_envelope(Envelope::new(
                    u64::from(i),
                    None,
                    Payload::AssetPutChunk(AssetPutChunk {
                        hash16: [0xAA; 16],
                        offset: i * 1024,
                        data: vec![1, 2, 3],
                    }),
                ))
                .expect("bulk enqueue");
        }

        // Enqueue 2 regular credit-consuming control frames AFTER bulk
        sched
            .enqueue_envelope(Envelope::new(
                100,
                None,
                Payload::Toast(Toast {
                    message: "one".to_string(),
                    duration_ms: 1000,
                }),
            ))
            .expect("toast 1");
        sched
            .enqueue_envelope(Envelope::new(
                101,
                None,
                Payload::Toast(Toast {
                    message: "two".to_string(),
                    duration_ms: 1000,
                }),
            ))
            .expect("toast 2");

        // Control frames drain BEFORE any bulk frame
        let (lane1, env1) = sched.pop_next_sendable(&mut credits).expect("1");
        assert_eq!(lane1, Lane::Control);
        assert_eq!(env1.seq, 100);

        let (lane2, env2) = sched.pop_next_sendable(&mut credits).expect("2");
        assert_eq!(lane2, Lane::Control);
        assert_eq!(env2.seq, 101);

        // Now bulk drains up to its 2 credits
        let (lane3, env3) = sched.pop_next_sendable(&mut credits).expect("3");
        assert_eq!(lane3, Lane::Bulk);
        assert_eq!(env3.seq, 0);

        let (lane4, env4) = sched.pop_next_sendable(&mut credits).expect("4");
        assert_eq!(lane4, Lane::Bulk);
        assert_eq!(env4.seq, 1);

        // Bulk credits are now 0 -> cannot send more bulk
        assert!(sched.pop_next_sendable(&mut credits).is_none());
        assert_eq!(credits.outbound_credits(Lane::Bulk), 0);
        assert_eq!(credits.outbound_credits(Lane::Control), 2);

        // Even while bulk is stalled with 0 credits, new control frames still send immediately!
        sched
            .enqueue_envelope(Envelope::new(
                102,
                None,
                Payload::Toast(Toast {
                    message: "three".to_string(),
                    duration_ms: 1000,
                }),
            ))
            .expect("toast 3");
        let (lane5, env5) = sched.pop_next_sendable(&mut credits).expect("5");
        assert_eq!(lane5, Lane::Control);
        assert_eq!(env5.seq, 102);
        assert_eq!(credits.outbound_credits(Lane::Control), 1);

        // Peer grants 2 bulk credits -> bulk resumes
        assert_eq!(
            credits.on_credit_grant(CreditGrant {
                lane: Lane::Bulk,
                credits: 2
            }),
            2
        );
        let (lane6, env6) = sched.pop_next_sendable(&mut credits).expect("6");
        assert_eq!(lane6, Lane::Bulk);
        assert_eq!(env6.seq, 2);
    }

    #[test]
    fn credit_exempt_frames_bypass_zero_credits_to_avoid_deadlock() {
        let mut credits = CreditWindow::new(FlowConfig {
            initial_control_credits: 0,
            initial_bulk_credits: 0,
            ..FlowConfig::default()
        })
        .expect("valid");
        let mut sched = PriorityScheduler::new(8, 8);

        sched
            .enqueue_envelope(Envelope::new(
                1,
                None,
                Payload::CreditGrant(CreditGrant {
                    lane: Lane::Control,
                    credits: 4,
                }),
            ))
            .expect("grant enqueue");

        let (lane, env) = sched
            .pop_next_sendable(&mut credits)
            .expect("credit grant must send even at 0 outbound credits");
        assert_eq!(lane, Lane::Control);
        assert_eq!(env.seq, 1);
    }

    #[test]
    fn inbound_threshold_emits_grants_and_caps_outbound() {
        let mut credits = CreditWindow::new(FlowConfig {
            initial_control_credits: 2,
            initial_bulk_credits: 1,
            max_control_credits: 8,
            max_bulk_credits: 4,
            control_grant_threshold: 3,
            bulk_grant_threshold: 2,
        })
        .expect("valid");

        assert!(credits.on_inbound_processed(Lane::Control).is_none());
        assert!(credits.on_inbound_processed(Lane::Control).is_none());
        assert_eq!(
            credits.on_inbound_processed(Lane::Control),
            Some(CreditGrant {
                lane: Lane::Control,
                credits: 3
            })
        );

        // Partial inbound count can be flushed explicitly
        assert!(credits.on_inbound_processed(Lane::Bulk).is_none());
        assert_eq!(
            credits.flush_inbound_grant(Lane::Bulk),
            Some(CreditGrant {
                lane: Lane::Bulk,
                credits: 1
            })
        );
        assert!(credits.flush_inbound_grant(Lane::Bulk).is_none());

        // Huge peer credit grant is clamped safely without overflow
        let new_bal = credits.on_credit_grant(CreditGrant {
            lane: Lane::Control,
            credits: u32::MAX,
        });
        assert_eq!(new_bal, 8);
    }

    #[test]
    fn full_bulk_queue_does_not_block_control_queue() {
        let mut sched: PriorityScheduler<u32> = PriorityScheduler::new(2, 2);
        sched.enqueue(Lane::Bulk, 1).expect("b1");
        sched.enqueue(Lane::Bulk, 2).expect("b2");
        assert_eq!(
            sched.enqueue(Lane::Bulk, 3),
            Err(FlowError::QueueFull {
                lane: Lane::Bulk,
                capacity: 2
            })
        );
        // Control queue still accepts items independently
        sched.enqueue(Lane::Control, 99).expect("c1");
        assert_eq!(sched.pending_len(Lane::Control), 1);
        assert_eq!(sched.pending_len(Lane::Bulk), 2);
    }

    #[test]
    fn config_rejects_grant_threshold_above_max_credits() {
        let bad_ctrl = FlowConfig {
            max_control_credits: 4,
            initial_control_credits: 2,
            control_grant_threshold: 5,
            ..FlowConfig::default()
        };
        assert!(matches!(
            CreditWindow::new(bad_ctrl),
            Err(FlowError::InvalidConfig(_))
        ));

        let bad_bulk = FlowConfig {
            max_bulk_credits: 2,
            initial_bulk_credits: 1,
            bulk_grant_threshold: 3,
            ..FlowConfig::default()
        };
        assert!(matches!(
            CreditWindow::new(bad_bulk),
            Err(FlowError::InvalidConfig(_))
        ));
    }

    #[test]
    fn release_all_and_ping_pong_are_credit_exempt_and_never_inflate_credits() {
        let mut credits = CreditWindow::new(FlowConfig {
            initial_control_credits: 0,
            initial_bulk_credits: 0,
            control_grant_threshold: 1,
            bulk_grant_threshold: 1,
            ..FlowConfig::default()
        })
        .expect("valid");
        let mut sched = PriorityScheduler::new(8, 8);

        assert!(MsgType::Ping.is_credit_exempt());
        assert!(MsgType::Pong.is_credit_exempt());

        sched
            .enqueue_envelope(Envelope::new(
                9,
                None,
                Payload::ReleaseAll(ReleaseAll {
                    reason: ReleaseReason::SessionDrop,
                }),
            ))
            .expect("enqueue release_all");
        sched
            .enqueue_envelope(Envelope::new(
                10,
                None,
                Payload::Ping(PingPong { ts_ms: 1 }),
            ))
            .expect("enqueue ping");
        sched
            .enqueue_envelope(Envelope::new(
                11,
                None,
                Payload::Pong(PingPong { ts_ms: 1 }),
            ))
            .expect("enqueue pong");

        let (lane, env) = sched
            .pop_next_sendable(&mut credits)
            .expect("ReleaseAll must bypass zero credits");
        assert_eq!(lane, Lane::Control);
        assert_eq!(env.msg_type(), MsgType::ReleaseAll);

        let (_, keepalive_req) = sched
            .pop_next_sendable(&mut credits)
            .expect("Ping must bypass zero credits");
        assert_eq!(keepalive_req.msg_type(), MsgType::Ping);

        let (_, keepalive_reply) = sched
            .pop_next_sendable(&mut credits)
            .expect("Pong must bypass zero credits");
        assert_eq!(keepalive_reply.msg_type(), MsgType::Pong);
        assert_eq!(credits.outbound_credits(Lane::Control), 0);

        // Exempt inbound messages never emit CreditGrant (prevents credit-inflation loops)
        assert!(credits.on_inbound_msg(MsgType::CreditGrant).is_none());
        assert!(credits.on_inbound_msg(MsgType::Ping).is_none());
        assert!(credits.on_inbound_msg(MsgType::Pong).is_none());
        assert!(credits.on_inbound_msg(MsgType::ReleaseAll).is_none());
        assert!(credits.on_inbound_msg(MsgType::Hello).is_none());
        assert!(credits.on_inbound_msg(MsgType::ProvisionNetAck).is_none());

        // Non-exempt messages still trigger normal grants
        assert_eq!(
            credits.on_inbound_msg(MsgType::ProvisionNet),
            Some(CreditGrant {
                lane: Lane::Control,
                credits: 1
            })
        );
        assert_eq!(
            credits.on_inbound_msg(MsgType::InputEvent),
            Some(CreditGrant {
                lane: Lane::Control,
                credits: 1
            })
        );
        assert_eq!(
            credits.on_inbound_msg(MsgType::AssetPutChunk),
            Some(CreditGrant {
                lane: Lane::Bulk,
                credits: 1
            })
        );
    }

    #[test]
    fn control_burst_limit_prevents_indefinite_bulk_starvation() {
        let mut credits = CreditWindow::new(FlowConfig {
            initial_control_credits: 32,
            initial_bulk_credits: 8,
            max_control_credits: 64,
            max_bulk_credits: 32,
            ..FlowConfig::default()
        })
        .expect("valid");
        let mut sched: PriorityScheduler<u32> = PriorityScheduler::with_max_control_burst(32, 8, 8);

        for i in 0..12 {
            sched.enqueue(Lane::Control, i).expect("ctrl");
        }
        for i in 100..102 {
            sched.enqueue(Lane::Bulk, i).expect("bulk");
        }

        // First 8 sends are Control
        for expected in 0..8 {
            let (lane, item) = sched.pop_next_sendable(&mut credits).expect("ctrl burst");
            assert_eq!(lane, Lane::Control);
            assert_eq!(item, expected);
        }

        // 9th send MUST yield to Bulk!
        let (lane, item) = sched
            .pop_next_sendable(&mut credits)
            .expect("bulk anti-starvation slot");
        assert_eq!(lane, Lane::Bulk);
        assert_eq!(item, 100);

        // Remaining 4 Control frames go next, then final Bulk frame
        for expected in 8..12 {
            let (lane, item) = sched.pop_next_sendable(&mut credits).expect("ctrl resume");
            assert_eq!(lane, Lane::Control);
            assert_eq!(item, expected);
        }
        let (lane, item) = sched.pop_next_sendable(&mut credits).expect("final bulk");
        assert_eq!(lane, Lane::Bulk);
        assert_eq!(item, 101);
    }
}
