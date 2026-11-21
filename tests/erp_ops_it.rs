//! Parts leave stock and the invoice is drafted only through ERP's operations (`inventory.company.issue_stock`,
//! `selling.company.draft_invoice`, called with `uses` and `Kernel::call_tx` in the work order's transaction, each under a key
//! made from the work order). Written against ERP's `erp-ops-fs` description (gapclose/queue/erp.md): they pass once ERP
//! offers those operations. `FERRUM_FIELD_SERVICE_TEST_DATABASE_URL`, emptied first; each test its own workspace.

mod common;
use common::*;
use rust_decimal::Decimal;
use serde_json::json;
use uuid::Uuid;

/// A stock item with `qty` of it on hand at a warehouse of the shop's company, at a cost of 8 each.
async fn stocked(shop: &Shop, qty: &str) -> (Uuid, Uuid) {
    let admin = &shop.admin;
    let first = |rows: Vec<ferrum_kernel::Doc>| uid(&rows[0]);
    let all = first(shop.list(admin, "Warehouse", json!({"warehouse_name": "All Warehouses", "company": shop.company.to_string()})).await);
    let van = uid(&shop
        .insert(admin, "Warehouse", json!({"warehouse_name": "Van A", "company": shop.company.to_string(), "parent_warehouse": all.to_string()}))
        .await);
    let products = first(shop.list(admin, "ItemGroup", json!({"group_name": "Products"})).await);
    let nos = first(shop.list(admin, "Uom", json!({"uom_name": "Nos"})).await);
    let filter = uid(&shop
        .insert(admin, "Item", json!({"item_code": "FILTER", "item_name": "Magnetic filter", "item_group": products.to_string(), "stock_uom": nos.to_string(), "is_stock_item": true}))
        .await);
    let opening = shop
        .insert(
            admin,
            "StockEntry",
            json!({"company": shop.company.to_string(), "purpose": "Opening Stock", "items": [{"item": filter.to_string(), "qty": qty, "basic_rate": "8", "target_warehouse": van.to_string()}]}),
        )
        .await;
    shop.k.submit(admin, "StockEntry", uid(&opening), None).await.expect("opening stock");
    (filter, van)
}

async fn on_hand(shop: &Shop, van: Uuid) -> i64 {
    shop.count("select coalesce(sum(qty), 0)::bigint from stock_balance where tenant_id = $1 and warehouse_id = $2", van).await
}

/// A job Alice worked on site with `qty` of `item` from `van`, not yet completed.
async fn worked(shop: &Shop, item: Uuid, van: Uuid, qty: &str) -> Uuid {
    let wo = shop.job(json!({})).await;
    shop.on_site(wo, 9).await;
    shop.update(&shop.alice_u, "ServiceWorkOrder", wo, json!({"parts": [{"item": item.to_string(), "qty": qty, "warehouse": van.to_string()}]})).await;
    wo
}

#[test]
fn parts_leave_stock_through_erp_once() {
    run(async {
        let shop = Shop::open("eo1").await;
        let (filter, van) = stocked(&shop, "10").await;
        let wo = worked(&shop, filter, van, "2").await;
        shop.act(&shop.admin, "ServiceWorkOrder", wo, "complete", json!({})).await;
        assert_eq!(on_hand(&shop, van).await, 8, "two went out");
        let job = shop.get("ServiceWorkOrder", wo).await;
        let part = &job["parts"][0];
        let entry = uid(&part["stock_entry"]);
        assert_eq!(uid(&job["stock_entry"]), entry, "the work order names the entry of its only part");
        assert_eq!(dec(&part["cost"]), Decimal::from(16), "the value ERP issued is the part's cost: {part:?}");
        assert_eq!(dec(&job["parts_cost"]), Decimal::from(16));
        let made = shop.k.get(&shop.admin, "StockEntry", entry, false).await.expect("ERP's entry");
        assert_eq!((made["purpose"].as_str(), made["docstatus"].as_i64()), (Some("Material Issue"), Some(1)));
        // Completing again is refused, and nothing goes out twice.
        assert!(shop.try_act(&shop.admin, "ServiceWorkOrder", wo, "complete", json!({})).await.is_err());
        assert_eq!(on_hand(&shop, van).await, 8);
    });
}

/// What a technician did before ERP's operations: completing the job is the right, whatever stock rights they hold.
/// ERP's `issue_stock` acts as the person (their own rights to make and submit a stock entry), so it refuses Alice.
#[test]
#[ignore = "waits for ERP's issue_stock to act under the app's use (a technician holds no stock rights): see field-service-STATE.md"]
fn a_technician_completes_a_job_with_stock_parts() {
    run(async {
        let shop = Shop::open("eo0").await;
        let (filter, van) = stocked(&shop, "10").await;
        let wo = worked(&shop, filter, van, "2").await;
        shop.act(&shop.alice_u, "ServiceWorkOrder", wo, "complete", json!({})).await;
        assert_eq!(on_hand(&shop, van).await, 8);
    });
}

#[test]
fn a_cancelled_completion_gives_the_parts_back() {
    run(async {
        let shop = Shop::open("eo2").await;
        let (filter, van) = stocked(&shop, "10").await;
        let wo = worked(&shop, filter, van, "3").await;
        shop.act(&shop.admin, "ServiceWorkOrder", wo, "complete", json!({})).await;
        assert_eq!(on_hand(&shop, van).await, 7);
        shop.k.cancel(&shop.manager, "ServiceWorkOrder", wo, None).await.expect("cancelled");
        assert_eq!(on_hand(&shop, van).await, 10, "back on the van");
    });
}

#[test]
fn not_enough_stock_is_refused_and_leaves_the_job_open() {
    run(async {
        let shop = Shop::open("eo3").await;
        let (filter, van) = stocked(&shop, "1").await;
        let wo = worked(&shop, filter, van, "2").await;
        assert!(shop.try_act(&shop.alice_u, "ServiceWorkOrder", wo, "complete", json!({})).await.is_err());
        assert_eq!(on_hand(&shop, van).await, 1);
        let job = shop.get("ServiceWorkOrder", wo).await;
        assert_eq!(job["docstatus"].as_i64(), Some(0), "still being worked: {job:?}");
    });
}

fn invoices_of(job: &ferrum_kernel::Doc) -> Option<Uuid> {
    job.get("sales_invoice").filter(|v| !v.is_null()).map(uid)
}

#[test]
fn an_invoice_is_made_once_per_work_order() {
    run(async {
        let shop = Shop::open("eo4").await;
        let wo = shop.job(json!({})).await;
        shop.completed(wo, 9).await;
        shop.act(&shop.manager, "ServiceWorkOrder", wo, "create_invoice", json!({})).await;
        let invoice = invoices_of(&shop.get("ServiceWorkOrder", wo).await).expect("invoiced");
        refused(shop.try_act(&shop.manager, "ServiceWorkOrder", wo, "create_invoice", json!({})).await, "invalid", "is not available");
        assert_eq!(shop.list(&shop.admin, "SalesInvoice", json!({})).await.len(), 1, "one invoice");
        // The invoice is ERP's draft, for the customer, at the lines' amounts: the parking expense, once.
        let made = shop.k.get(&shop.admin, "SalesInvoice", invoice, false).await.expect("ERP's draft");
        assert_eq!((made["docstatus"].as_i64(), uid(&made["customer"])), (Some(0), shop.acme));
        assert_eq!(dec(&made["grand_total"]), dec(&json!("12.50")), "{made:?}");
    });
}

#[test]
fn a_deleted_invoice_is_made_again_under_a_new_key() {
    run(async {
        let shop = Shop::open("eo5").await;
        let wo = shop.job(json!({})).await;
        shop.completed(wo, 9).await;
        shop.act(&shop.manager, "ServiceWorkOrder", wo, "create_invoice", json!({})).await;
        let first = invoices_of(&shop.get("ServiceWorkOrder", wo).await).expect("invoiced");
        shop.k.delete(&shop.admin, "SalesInvoice", first, None).await.expect("a draft is deleted");
        assert!(invoices_of(&shop.get("ServiceWorkOrder", wo).await).is_none(), "released");
        shop.act(&shop.manager, "ServiceWorkOrder", wo, "create_invoice", json!({})).await;
        let second = invoices_of(&shop.get("ServiceWorkOrder", wo).await).expect("invoiced again");
        assert_ne!(first, second, "not the dead invoice again");
        assert_eq!(shop.list(&shop.admin, "SalesInvoice", json!({})).await.len(), 1);
    });
}

#[test]
fn invoicing_needs_the_right_to_create_invoices() {
    run(async {
        let shop = Shop::open("eo6").await;
        let wo = shop.job(json!({})).await;
        shop.completed(wo, 9).await;
        refused(shop.try_act(&shop.alice_u, "ServiceWorkOrder", wo, "create_invoice", json!({})).await, "forbidden", "");
        assert!(invoices_of(&shop.get("ServiceWorkOrder", wo).await).is_none());
        assert!(shop.list(&shop.admin, "SalesInvoice", json!({})).await.is_empty());
    });
}
