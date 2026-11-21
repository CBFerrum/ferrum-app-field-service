//! ERP's operations, the only way this app moves stock or drafts an invoice: declared under `uses` in the package and
//! called with `Kernel::call_tx` in the caller's own transaction (Ferrum docs/app-contract.md, "Using another app's
//! operations"), each once per key made from the record they are for. There is no Rust dependency on ERP: when the
//! operation is not there (ERP absent, or older than this app was built for) the feature says so and does nothing.

use crate::notify;
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::{Ctx, Error, Kernel, Result, Tx};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::str::FromStr;
use uuid::Uuid;

/// The operations, one constant each: ERP's owner names them (`gapclose/queue/erp.md`, `erp-ops-fs`), and the version
/// ranges beside them are in `packages/field_service/package.yaml` (`uses`).
pub(crate) const ISSUE_STOCK: &str = "inventory.company.issue_stock";
pub(crate) const DRAFT_INVOICE: &str = "selling.company.draft_invoice";
pub(crate) const CANCEL_ISSUE: &str = "inventory.company.cancel_issue";
pub(crate) const STOCK_AVAILABLE: &str = "inventory.company.stock_available";
pub(crate) const PRICE_DOCUMENT: &str = "selling.company.price_document";

/// A decimal as the kernel gives one: text, or a number; none (zero) for anything else.
pub(crate) fn decimal(v: &Value) -> Decimal {
    match v {
        Value::String(t) => Decimal::from_str(t).unwrap_or_default(),
        Value::Number(n) => Decimal::from_str(&n.to_string()).unwrap_or_default(),
        _ => Decimal::ZERO,
    }
}

/// A serialized part's serial numbers, as typed: one a line, or separated by commas.
pub(crate) fn serials(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or_default().split(['\n', ',']).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect()
}

/// Operation `capability` on the company `company` with `params`, as this app for `ctx`'s person, in `tx`, once per
/// `key` (none for a query). `what` names the feature for the person when the operation is not there.
async fn call(k: &Kernel, ctx: &Ctx, tx: &mut Tx, capability: &str, company: Uuid, params: Value, key: Option<String>, what: &str) -> Result<Value> {
    let mut inv = Invocation::new(capability, json!({"id": company.to_string(), "params": params}));
    if let Some(key) = key {
        inv = inv.key(key);
    }
    k.call_tx(&notify::handle(k)?, ctx, tx, &inv).await.map(|done| done.result).map_err(|e| absent(e, capability, what))
}

/// An operation that is not there (ERP not installed, or older than this app was built for) says so in the feature's
/// words and does nothing; every other refusal is the operation's own, unchanged.
fn absent(e: Error, capability: &str, what: &str) -> Error {
    if e.code() == "capability_unavailable" {
        Error::invalid(format!("{what} needs ERP's {capability}, which is not installed here (install or update ERP): {e}"))
    } else {
        e
    }
}

/// One stock item taken out of `warehouse` on the work order `work_order`, for the part row `part` (the key): ERP's
/// stock entry id and the value it issued. A repeat of the same part answers the first.
pub(crate) struct Issued {
    pub entry: Uuid,
    pub value: Decimal,
}

pub(crate) struct Line<'a> {
    pub item: Uuid,
    pub qty: &'a Value,
    pub batch: Option<&'a str>,
    pub serial: Option<&'a str>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn issue_stock(
    k: &Kernel,
    ctx: &Ctx,
    tx: &mut Tx,
    company: Uuid,
    warehouse: Uuid,
    work_order: Uuid,
    label: &str,
    part: Uuid,
    line: Line<'_>,
) -> Result<Issued> {
    let mut row = json!({"item": line.item.to_string(), "qty": line.qty});
    if let Some(b) = line.batch {
        row["batch"] = json!(b);
    }
    if let Some(s) = line.serial {
        row["serial"] = json!(s);
    }
    let params = json!({
        // A job's parts are consumed in doing the work: charged to the company's cost of goods sold (never an account chosen here).
        "charge_to": "cogs_account",
        "warehouse": warehouse.to_string(),
        "posting_date": ctx.today().to_string(),
        "reference": {"entity": "ServiceWorkOrder", "id": work_order.to_string(), "label": label},
        "lines": [row],
    });
    // The work order's id and the part's row: completing twice, or a retry after a lost answer, issues once.
    let key = format!("issue:{work_order}:{part}");
    let done = call(k, ctx, tx, ISSUE_STOCK, company, params, Some(key), "taking parts out of stock").await?;
    let entry = done.get("id").and_then(Value::as_str).and_then(|v| v.parse().ok()).ok_or_else(|| Error::internal("ERP's stock issue answered no id"))?;
    Ok(Issued { entry, value: done.pointer("/value/amount").map(decimal).unwrap_or_default() })
}

/// Gives an issue ERP made for this app back to stock, once: asked again of a cancelled one ERP answers the same.
pub(crate) async fn cancel_issue(k: &Kernel, ctx: &Ctx, tx: &mut Tx, company: Uuid, work_order: Uuid, entry: Uuid) -> Result<()> {
    let key = format!("cancel:{work_order}:{entry}");
    call(k, ctx, tx, CANCEL_ISSUE, company, json!({"entry": entry.to_string()}), Some(key), "giving parts back to stock").await.map(|_| ())
}

/// How much of each (item, warehouse) is on hand, in the item's unit: nothing of cost. A pair ERP does not list has none.
pub(crate) async fn available(
    k: &Kernel,
    ctx: &Ctx,
    tx: &mut Tx,
    company: Uuid,
    wanted: &[(Uuid, Uuid)],
) -> Result<std::collections::HashMap<(Uuid, Uuid), Decimal>> {
    if wanted.is_empty() {
        return Ok(Default::default());
    }
    let lines: Vec<Value> = wanted.iter().map(|(i, w)| json!({"item": i.to_string(), "warehouse": w.to_string()})).collect();
    let done = call(k, ctx, tx, STOCK_AVAILABLE, company, json!({"lines": lines}), None, "checking stock").await?;
    let id = |l: &Value, key: &str| l.get(key).and_then(Value::as_str).and_then(|v| v.parse::<Uuid>().ok());
    Ok(done
        .get("lines")
        .and_then(Value::as_array)
        .map(|ls| ls.iter().filter_map(|l| Some(((id(l, "item")?, id(l, "warehouse")?), l.get("qty").map(decimal).unwrap_or_default()))).collect())
        .unwrap_or_default())
}

/// What ERP's selling engine says each item line would be priced at for `customer`, in the order given: the line's
/// rate. Nothing is saved. A line it cannot price is refused by it, naming the item.
pub(crate) async fn price(k: &Kernel, ctx: &Ctx, tx: &mut Tx, company: Uuid, customer: &Value, items: &[Value]) -> Result<Vec<Decimal>> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let document = json!({"customer": customer, "items": items}).to_string();
    let done = call(k, ctx, tx, PRICE_DOCUMENT, company, json!({"document": document}), None, "pricing the invoice's lines").await?;
    let priced = done.pointer("/document/items").and_then(Value::as_array).cloned().unwrap_or_default();
    if priced.len() != items.len() {
        return Err(Error::internal("ERP priced a different number of lines than were asked"));
    }
    Ok(priced.iter().map(|l| l.get("rate").or_else(|| l.get("price_list_rate")).map(decimal).unwrap_or_default()).collect())
}

/// A draft invoice of ERP's for `work_order`: its id and number. `attempt` makes the key: a work order whose invoice was
/// deleted or cancelled is invoiced again under the next one, never answered with the dead invoice.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn draft_invoice(
    k: &Kernel,
    ctx: &Ctx,
    tx: &mut Tx,
    company: Uuid,
    customer: &Value,
    currency: Uuid,
    work_order: Uuid,
    label: &str,
    attempt: i64,
    lines: Vec<Value>,
) -> Result<Uuid> {
    let params = json!({
        "customer": customer,
        "currency": currency.to_string(),
        "reference": {"entity": "ServiceWorkOrder", "id": work_order.to_string(), "label": label},
        "lines": lines,
    });
    let key = format!("invoice:{work_order}:{attempt}");
    let done = call(k, ctx, tx, DRAFT_INVOICE, company, params, Some(key), "invoicing a work order").await?;
    done.get("id").and_then(Value::as_str).and_then(|v| v.parse().ok()).ok_or_else(|| Error::internal("ERP's draft invoice answered no id"))
}

#[cfg(test)]
mod tests {
    use super::{absent, serials};
    use ferrum_kernel::Error;

    #[test]
    fn an_operation_that_is_not_there_says_which_and_what_for() {
        let gone = Error::Refused { code: "capability_unavailable", status: 503, message: "x is not installed in this workspace".into(), pointer: None };
        let e = absent(gone, "inventory.company.issue_stock", "taking parts out of stock");
        assert_eq!(e.code(), "invalid");
        assert!(e.to_string().contains("taking parts out of stock needs ERP's inventory.company.issue_stock"), "{e}");
        let other = absent(Error::Forbidden("no".into()), "x", "y");
        assert_eq!(other.code(), "forbidden", "an operation's own refusal is not rewritten");
    }

    #[test]
    fn serials_are_split_by_line_or_comma() {
        assert_eq!(serials(Some("A1, A2\nA3 ,, ")), ["A1", "A2", "A3"]);
        assert!(serials(None).is_empty());
    }
}
