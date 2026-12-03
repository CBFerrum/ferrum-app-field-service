//! The price book and the call-out charge (`FERRUM_FIELD_SERVICE_TEST_DATABASE_URL`, emptied first; each test its own
//! workspace): a task is invoiced at the price it had when it was added to the job, a call-out once per visit on site,
//! and the invoice's totals are ERP's.

mod common;
use common::*;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::str::FromStr;
use uuid::Uuid;

fn n(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

async fn task(shop: &Shop, name: &str, price: &str) -> Uuid {
    uid(&shop.insert(&shop.manager, "ServiceTask", json!({"task_name": name, "item": shop.labour_item.to_string(), "price": price})).await)
}

/// A job on site with Alice, from `hour` tomorrow.
async fn on_site(shop: &Shop, hour: u32) -> Uuid {
    let wo = shop.job(json!({})).await;
    shop.on_site(wo, hour).await;
    wo
}

async fn complete_and_invoice(shop: &Shop, wo: Uuid) -> ferrum_kernel::Result<Value> {
    shop.act(&shop.alice_u, "ServiceWorkOrder", wo, "complete", json!({})).await;
    let made = shop.try_act(&shop.manager, "ServiceWorkOrder", wo, "create_invoice", json!({})).await?;
    Ok(Value::Object(shop.get("SalesInvoice", uid(&made["id"])).await))
}

fn lines(inv: &Value) -> Vec<(Value, Decimal, Decimal, Value)> {
    inv["items"].as_array().unwrap().iter().map(|l| (l["item"].clone(), dec(&l["qty"]), dec(&l["rate"]), l["discount_percent"].clone())).collect()
}

#[test]
fn a_task_is_invoiced_at_its_fixed_price() {
    run(async {
        let shop = Shop::open("pb1").await;
        let flush = task(&shop, "Power flush", "45.50").await;
        let wo = on_site(&shop, 9).await;
        let w = shop.update(&shop.alice_u, "ServiceWorkOrder", wo, json!({"tasks": [{"task": flush.to_string(), "qty": "2"}]})).await;
        assert_eq!(dec(&w["tasks"][0]["price"]), n("45.5"));
        let inv = complete_and_invoice(&shop, wo).await.expect("invoiced");
        assert_eq!(lines(&inv), [(json!(shop.labour_item.to_string()), n("2"), n("45.5"), json!("0"))]);
    });
}

#[test]
fn a_price_book_change_leaves_the_job() {
    run(async {
        let shop = Shop::open("pb2").await;
        let flush = task(&shop, "Power flush", "45.50").await;
        let wo = on_site(&shop, 9).await;
        shop.update(&shop.alice_u, "ServiceWorkOrder", wo, json!({"tasks": [{"task": flush.to_string(), "qty": "1"}]})).await;
        shop.update(&shop.manager, "ServiceTask", flush, json!({"price": "99"})).await;
        let rows = shop.get("ServiceWorkOrder", wo).await["tasks"].clone();
        let w = shop.update(&shop.alice_u, "ServiceWorkOrder", wo, json!({"tasks": rows, "work_notes": "saved again"})).await;
        assert_eq!(dec(&w["tasks"][0]["price"]), n("45.5"));
        let inv = complete_and_invoice(&shop, wo).await.expect("invoiced");
        assert_eq!(lines(&inv)[0].2, n("45.5"));
    });
}

#[test]
fn a_price_sent_by_the_caller_is_ignored() {
    run(async {
        let shop = Shop::open("pb3").await;
        let flush = task(&shop, "Power flush", "45.50").await;
        let wo = on_site(&shop, 9).await;
        let w = shop.update(&shop.alice_u, "ServiceWorkOrder", wo, json!({"tasks": [{"task": flush.to_string(), "qty": "1", "price": "1"}]})).await;
        assert_eq!(dec(&w["tasks"][0]["price"]), n("45.5"), "a new row");
        let mut rows = w["tasks"].clone();
        rows[0]["price"] = json!("2");
        let w = shop.update(&shop.dispatcher, "ServiceWorkOrder", wo, json!({"tasks": rows})).await;
        assert_eq!(dec(&w["tasks"][0]["price"]), n("45.5"), "a row kept");
    });
}

#[test]
fn an_inactive_task_is_not_added() {
    run(async {
        let shop = Shop::open("pb4").await;
        let flush = task(&shop, "Power flush", "45.50").await;
        let wo = on_site(&shop, 9).await;
        let w = shop.update(&shop.alice_u, "ServiceWorkOrder", wo, json!({"tasks": [{"task": flush.to_string(), "qty": "1"}]})).await;
        shop.update(&shop.manager, "ServiceTask", flush, json!({"active": false})).await;
        let mut rows = w["tasks"].as_array().unwrap().clone();
        rows.push(json!({"task": flush.to_string(), "qty": "1"}));
        refused(shop.try_update(&shop.alice_u, "ServiceWorkOrder", wo, json!({"tasks": rows})).await, "invalid", "no longer in the price book");
        let kept = shop.update(&shop.alice_u, "ServiceWorkOrder", wo, json!({"tasks": w["tasks"], "work_notes": "kept"})).await;
        assert_eq!(kept["tasks"].as_array().unwrap().len(), 1, "a row added before stays");
    });
}

#[test]
fn a_covered_job_shows_tasks_free() {
    run(async {
        let shop = Shop::open("pb5").await;
        let c = shop
            .insert(
                &shop.manager,
                "ServiceContract",
                json!({"company": shop.company.to_string(), "customer": shop.acme.to_string(), "start_date": (today() - chrono::Duration::days(1)).to_string(),
                       "end_date": (today() + chrono::Duration::days(300)).to_string(), "covers_labour": true}),
            )
            .await;
        shop.k.submit(&shop.manager, "ServiceContract", uid(&c), None).await.expect("active");
        let flush = task(&shop, "Power flush", "45.50").await;
        let wo = on_site(&shop, 9).await;
        shop.update(&shop.alice_u, "ServiceWorkOrder", wo, json!({"tasks": [{"task": flush.to_string(), "qty": "1"}]})).await;
        let inv = complete_and_invoice(&shop, wo).await.expect("invoiced");
        let line = &inv["items"][0];
        assert_eq!((line["discount_percent"].clone(), dec(&line["amount"])), (json!("100"), n("0")));
        assert!(line["description"].as_str().unwrap().contains("covered by contract"), "{line}");
    });
}

#[test]
fn a_call_out_is_charged_per_visit() {
    run(async {
        let shop = Shop::open("pb6").await;
        let callout = uid(&shop
            .insert(
                &shop.admin,
                "Item",
                json!({"item_code": "CALLOUT", "item_name": "Call-out", "is_stock_item": false,
            "item_group": shop.get("Item", shop.labour_item).await["item_group"], "stock_uom": shop.get("Item", shop.expense_item).await["stock_uom"]}),
            )
            .await);
        shop.update(&shop.manager, "FieldServiceSettings", shop.settings, json!({"callout_item": callout.to_string(), "callout_charge": "60"})).await;
        let wo = on_site(&shop, 9).await;
        // Not finished on the first visit: a second.
        shop.act(&shop.dispatcher, "ServiceWorkOrder", wo, "schedule", json!({"technician": shop.alice.to_string(), "start": iso(at(2, 9, 0))})).await;
        shop.act(&shop.dispatcher, "ServiceWorkOrder", wo, "dispatch", json!({})).await;
        shop.act(&shop.alice_u, "ServiceWorkOrder", wo, "arrive", json!({})).await;
        let inv = complete_and_invoice(&shop, wo).await.expect("invoiced");
        assert_eq!(lines(&inv), [(json!(callout.to_string()), n("2"), n("60"), json!("0"))]);
    });
}

#[test]
fn no_call_out_without_a_charge() {
    run(async {
        let shop = Shop::open("pb7").await;
        let flush = task(&shop, "Power flush", "45.50").await;
        shop.update(&shop.manager, "FieldServiceSettings", shop.settings, json!({"callout_item": shop.labour_item.to_string(), "callout_charge": "0"})).await;
        let wo = on_site(&shop, 9).await;
        shop.update(&shop.alice_u, "ServiceWorkOrder", wo, json!({"tasks": [{"task": flush.to_string(), "qty": "1"}]})).await;
        let inv = complete_and_invoice(&shop, wo).await.expect("invoiced");
        assert_eq!(lines(&inv).len(), 1, "the task only");
    });
}

#[test]
fn a_charge_without_its_item_refuses_the_invoice() {
    run(async {
        let shop = Shop::open("pb8").await;
        shop.update(&shop.manager, "FieldServiceSettings", shop.settings, json!({"callout_charge": "60"})).await;
        let wo = on_site(&shop, 9).await;
        refused(complete_and_invoice(&shop, wo).await, "invalid", "set the call-out item in Field Service Settings to invoice call-outs");
    });
}

#[test]
fn a_job_of_tasks_only_can_be_invoiced() {
    run(async {
        let shop = Shop::open("pb9").await;
        let flush = task(&shop, "Power flush", "45.50").await;
        let wo = on_site(&shop, 9).await;
        shop.update(&shop.alice_u, "ServiceWorkOrder", wo, json!({"tasks": [{"task": flush.to_string(), "qty": "1"}]})).await;
        let inv = complete_and_invoice(&shop, wo).await.expect("invoiced");
        assert_eq!(dec(&inv["net_total"]), n("45.5"));
    });
}

#[test]
fn the_invoice_total_is_the_engines() {
    run(async {
        let shop = Shop::open("pb10").await;
        let (flush, fit) = (task(&shop, "Power flush", "45.50").await, task(&shop, "Fit valve", "19.99").await);
        let wo = on_site(&shop, 9).await;
        shop.update(
            &shop.alice_u,
            "ServiceWorkOrder",
            wo,
            json!({"tasks": [{"task": flush.to_string(), "qty": "2"}, {"task": fit.to_string(), "qty": "3"}], "expenses": [{"expense_type": "Parking", "amount": "4.10"}]}),
        )
        .await;
        let inv = complete_and_invoice(&shop, wo).await.expect("invoiced");
        let sum: Decimal = inv["items"].as_array().unwrap().iter().map(|l| dec(&l["amount"])).sum();
        assert_eq!((dec(&inv["net_total"]), sum), (n("155.07"), n("155.07")), "91 + 59.97 + 4.10");
    });
}
