use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RequestKind {
    Receive,
    Purchase,
}

impl RequestKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Receive => "receive",
            Self::Purchase => "purchase",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "receive" => Some(Self::Receive),
            "purchase" => Some(Self::Purchase),
            _ => None,
        }
    }
}

impl fmt::Display for RequestKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RequestState {
    Registered,
    Settling,
    Settled,
    Opened,
    Cancelled,
    Review,
    Refunded,
}

impl RequestState {
    pub const ALL: [Self; 7] = [
        Self::Registered,
        Self::Settling,
        Self::Settled,
        Self::Opened,
        Self::Cancelled,
        Self::Review,
        Self::Refunded,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Registered => "registered",
            Self::Settling => "settling",
            Self::Settled => "settled",
            Self::Opened => "opened",
            Self::Cancelled => "cancelled",
            Self::Review => "review",
            Self::Refunded => "refunded",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "registered" => Some(Self::Registered),
            "settling" => Some(Self::Settling),
            "settled" => Some(Self::Settled),
            "opened" => Some(Self::Opened),
            "cancelled" => Some(Self::Cancelled),
            "review" => Some(Self::Review),
            "refunded" => Some(Self::Refunded),
            _ => None,
        }
    }

    pub const fn is_final(self) -> bool {
        matches!(self, Self::Opened | Self::Cancelled | Self::Refunded)
    }

    /// Single source of truth for allowed request state transitions.
    pub const fn can_transition_to(self, next: Self, kind: RequestKind) -> bool {
        match (self, next) {
            (Self::Registered, Self::Settling | Self::Cancelled) => true,
            (Self::Settling, Self::Settled | Self::Cancelled) => true,
            (Self::Settled, Self::Opened | Self::Review) => true,
            (Self::Settled, Self::Refunded) => matches!(kind, RequestKind::Purchase),
            (Self::Review, Self::Settled | Self::Refunded) => true,
            _ => false,
        }
    }

    /// Returns true if moving from `self` to `next` is valid for at least one request kind.
    pub const fn is_move_ever_allowed(self, next: Self) -> bool {
        self.can_transition_to(next, RequestKind::Receive)
            || self.can_transition_to(next, RequestKind::Purchase)
    }
}

impl fmt::Display for RequestState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OpenAttemptState {
    Reserved,
    Sent,
    Unknown,
    Opened,
    Cancelled,
}

impl OpenAttemptState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Reserved => "reserved",
            Self::Sent => "sent",
            Self::Unknown => "unknown",
            Self::Opened => "opened",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "reserved" => Some(Self::Reserved),
            "sent" => Some(Self::Sent),
            "unknown" => Some(Self::Unknown),
            "opened" => Some(Self::Opened),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    pub const fn is_active(self) -> bool {
        matches!(self, Self::Reserved | Self::Sent | Self::Unknown)
    }

    pub const fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (Self::Reserved, Self::Sent | Self::Cancelled)
                | (Self::Sent, Self::Opened | Self::Unknown)
                | (Self::Unknown, Self::Opened | Self::Cancelled)
        )
    }
}

impl fmt::Display for OpenAttemptState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FailureKind {
    Rejected,
    Ambiguous,
}

impl FailureKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rejected => "rejected",
            Self::Ambiguous => "ambiguous",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "rejected" => Some(Self::Rejected),
            "ambiguous" => Some(Self::Ambiguous),
            _ => None,
        }
    }
}

impl fmt::Display for FailureKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HtlcResolution {
    Pending,
    Settled,
    Failed,
}

impl HtlcResolution {
    pub const ALL: [Self; 3] = [Self::Pending, Self::Settled, Self::Failed];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Settled => "settled",
            Self::Failed => "failed",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending" => Some(Self::Pending),
            "settled" => Some(Self::Settled),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }

    /// Allowed resolution transitions: `pending -> settled` or `pending -> failed`.
    pub const fn can_transition_to(self, next: Self) -> bool {
        matches!((self, next), (Self::Pending, Self::Settled | Self::Failed))
    }
}

impl fmt::Display for HtlcResolution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AdminActionKind {
    PauseChannelOpening,
    ResumeChannelOpening,
    RefundRequest,
    ReturnToSettled,
    AcknowledgeChannel,
    MarkAttemptOpened,
    CancelSettlingRequest,
}

impl AdminActionKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PauseChannelOpening => "pause_channel_opening",
            Self::ResumeChannelOpening => "resume_channel_opening",
            Self::RefundRequest => "refund_request",
            Self::ReturnToSettled => "return_to_settled",
            Self::AcknowledgeChannel => "acknowledge_channel",
            Self::MarkAttemptOpened => "mark_attempt_opened",
            Self::CancelSettlingRequest => "cancel_settling_request",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pause_channel_opening" => Some(Self::PauseChannelOpening),
            "resume_channel_opening" => Some(Self::ResumeChannelOpening),
            "refund_request" => Some(Self::RefundRequest),
            "return_to_settled" => Some(Self::ReturnToSettled),
            "acknowledge_channel" => Some(Self::AcknowledgeChannel),
            "mark_attempt_opened" => Some(Self::MarkAttemptOpened),
            "cancel_settling_request" => Some(Self::CancelSettlingRequest),
            _ => None,
        }
    }
}

impl fmt::Display for AdminActionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
