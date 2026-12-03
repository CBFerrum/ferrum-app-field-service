//! Memberships (the `field_service_memberships` package, S3-13): a service contract with a subscription plan is billed every
//! period by Finance (ERP's add-on) while it runs, and its member discount comes off billable parts and labour of the
//! contract's work orders while the subscription is paid up. Finance is asked through its operations (`uses`,
//! `Kernel::call_tx`, in the contract's transaction); there is no Rust dependency on it, and without the connector a
//! contract works as before and no discount is given.

use crate::notify;
use async_trait::async_trait;
use ferrum_domain::util::{d, elevated, get, id, s, sys};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::{Ctx, Doc, DocHook, Error, HookCtx, Kernel, Result, Tx};
use rust_decimal::Decimal;
use serde_json::{Value, json};

pub(crate) const PACKAGE: &str = "field_service_memberships";
const CREATE: &str = "finance.subscription.create";
const CANCEL: &str = "finance.subscription.cancel_subscription";
const READ: &str = "finance.subscription.read";
/// A subscription in these states is paid up enough for its member discount.
const PAID_UP: [&str; 3] = ["Trialling", "Active", "Past Due"];

/// Starts and ends a contract's subscription with the contract.
pub(crate) struct Membership;

#[async_trait]
impl DocHook for Membership {
    fn name(&self) -> &'static str {
        "field-service.membership"
    }

    async fn on_submit(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let Some(plan) = id(doc, "fsmb_plan") else { return Ok(()) };
        let contract = id(doc, "id").ok_or_else(|| Error::internal("contract without id"))?;
        // No billing address: Finance takes the customer's.
        let values = json!({"customer": doc.get("customer"), "company": doc.get("company"), "start_date": doc.get("start_date"),
                            "end_date": doc.get("end_date"), "plans": [{"plan": plan.to_string(), "qty": 1}]});
        let ask = Invocation::new(CREATE, json!({"values": values})).key(format!("contract:{contract}"));
        // A refusal of Finance refuses the submit with Finance's words: a membership that is not billed must not become Active.
        let made = hc.kernel.call_tx(&notify::handle(hc.kernel)?, hc.ctx, hc.tx, &ask).await?.result;
        let subscription = made.get("id").cloned().ok_or_else(|| Error::internal("Finance made a subscription without an id"))?;
        let mut v = Doc::new();
        v.insert("fsmb_subscription".into(), subscription);
        hc.kernel.set_values_tx(&sys(hc.ctx), hc.tx, "ServiceContract", contract, v).await
    }

    async fn on_cancel(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        // A contract that reaches its end date needs no call: the subscription ends on the same day.
        let Some(subscription) = id(doc, "fsmb_subscription") else { return Ok(()) };
        let contract = id(doc, "id").ok_or_else(|| Error::internal("contract without id"))?;
        let reason = format!("Service contract {} was cancelled", s(doc, "number").unwrap_or_default());
        let ask = Invocation::new(CANCEL, json!({"id": subscription.to_string(), "params": {"at_period_end": true, "reason": reason}}))
            .key(format!("contract-cancel:{contract}"));
        hc.kernel.call_tx(&notify::handle(hc.kernel)?, hc.ctx, hc.tx, &ask).await?;
        Ok(())
    }
}

/// The member discount `percent` a subscription in `status` gives: all of it while paid up, none otherwise.
fn member_percent(status: Option<&str>, percent: Decimal) -> Decimal {
    if percent > Decimal::ZERO && status.is_some_and(|st| PAID_UP.contains(&st)) { percent } else { Decimal::ZERO }
}

/// The member discount (a percentage) of a work order's contract: zero unless the connector is installed, the work order
/// is on a contract with a subscription and a discount, and Finance says the subscription is paid up. Finance absent or
/// refusing gives no discount (design 2.9), said in the log.
pub(crate) async fn discount(k: &Kernel, ctx: &Ctx, tx: &mut Tx, wo: &Doc) -> Result<Decimal> {
    if !ctx.schema.packages.iter().any(|p| p == PACKAGE) {
        return Ok(Decimal::ZERO);
    }
    let Some(contract) = id(wo, "service_contract") else { return Ok(Decimal::ZERO) };
    let c = get(k, &sys(ctx), tx, "ServiceContract", contract).await?;
    let (Some(subscription), percent) = (id(&c, "fsmb_subscription"), d(&c, "fsmb_member_discount")) else { return Ok(Decimal::ZERO) };
    if percent <= Decimal::ZERO {
        return Ok(Decimal::ZERO);
    }
    // Read as the engine, bounded to this contract's one subscription (whoever invoices holds no right in Finance).
    let read = Invocation::new(READ, json!({"id": subscription.to_string()}));
    match k.call_tx(&notify::handle(k)?, &elevated(ctx), tx, &read).await {
        Ok(found) => Ok(member_percent(found.result.get("status").and_then(Value::as_str), percent)),
        Err(e) if e.is_retryable() => Err(e),
        Err(e) => {
            tracing::warn!(%contract, "no member discount: Finance did not answer for the contract's subscription: {e}");
            Ok(Decimal::ZERO)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_paid_up_subscription_gives_its_discount() {
        let ten = Decimal::from(10);
        for st in ["Trialling", "Active", "Past Due"] {
            assert_eq!(member_percent(Some(st), ten), ten, "{st}");
        }
        for st in ["Cancelled", "Completed", "Unpaid"] {
            assert_eq!(member_percent(Some(st), ten), Decimal::ZERO, "{st}");
        }
        assert_eq!(member_percent(None, ten), Decimal::ZERO, "no answer from Finance");
        assert_eq!(member_percent(Some("Active"), Decimal::ZERO), Decimal::ZERO, "no discount set");
    }
}
