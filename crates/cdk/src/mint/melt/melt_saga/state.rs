use std::collections::VecDeque;

use cdk_common::nuts::CurrencyUnit;
use cdk_common::Amount;
use uuid::Uuid;

use super::compensation::CompensatingAction;
use crate::cdk_payment::MakePaymentResponse;
use crate::mint::MeltQuote;

/// Initial state - only has operation ID.
///
/// The melt saga starts in this state. Only the `setup_melt` / `setup_with_lease`
/// methods are available. The operation ID is generated upfront, and the full
/// `Operation` (with amounts) is created during setup.
pub struct Initial {
    pub operation_id: Uuid,
}

/// Setup complete - has quote ready for internal-settlement check.
///
/// After successful setup (proofs reserved, quote state set to Pending), the saga
/// transitions to this state. Only `attempt_internal_settlement` (which transitions
/// to [`SettlementResolved`]) is available; external payment cannot be invoked
/// before checking internal settlement.
///
/// Compensations live only on pre-payment states (`SetupComplete` and
/// [`SettlementResolved`]) so post-payment states cannot compensate at compile time.
pub struct SetupComplete {
    pub quote: MeltQuote,
    pub(super) compensations: VecDeque<Box<dyn CompensatingAction>>,
}

/// Settlement resolved - internal settlement has been checked and either settled
/// internally or determined to require external payment.
///
/// Only `make_payment` is available in this state. Because `decision` is private
/// to the saga module and produced solely by `attempt_internal_settlement`, callers
/// cannot skip internal settlement, invoke it twice, or fabricate a decision.
pub struct SettlementResolved {
    pub quote: MeltQuote,
    pub(super) decision: SettlementDecision,
    pub(super) compensations: VecDeque<Box<dyn CompensatingAction>>,
}

/// Payment confirmed - has quote and payment result.
///
/// After successful payment (internal or external), the saga transitions to this
/// state. Only `finalize` is available; this state intentionally holds NO
/// compensations so compensating after a confirmed payment is unrepresentable.
pub struct PaymentConfirmed {
    pub quote: MeltQuote,
    pub payment_result: MakePaymentResponse,
    /// True when `persist_paid_payment` persisted `MeltSagaState::Finalizing`
    /// with the payment result's finalization data.
    pub finalization_persisted: bool,
}

/// Result of attempting internal settlement for a melt operation.
///
/// This enum represents the decision point in the melt flow:
/// - Internal settlement succeeded → skip external payment
/// - External payment required → proceed with payment backend call
#[derive(Debug, Clone)]
pub enum SettlementDecision {
    /// Payment was settled internally (melt-to-mint on the same mint).
    /// Contains the amount that was settled.
    Internal { amount: Amount<CurrencyUnit> },
    /// Payment requires external settlement via the payment backend.
    RequiresExternalPayment,
}
