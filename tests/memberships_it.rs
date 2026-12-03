//! Memberships through Finance (S3-13, `FERRUM_FIELD_SERVICE_TEST_DATABASE_URL`, emptied first; each test its own
//! workspace), with ERP and its real Finance add-on beside this app: a contract with a plan starts its subscription once
//! and cancels it at the period's end, and its member discount comes off what is not free while the subscription is paid
//! up. Without the connector a contract works as before.

mod common;
use common::*;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::str::FromStr;
use tokio::sync::OnceCell;
use uuid::Uuid;

static KIT: OnceCell<Kit> = OnceCell::const_new();

/// Field Service with its connector with Finance.
fn with_memberships() -> std::result::Result<Vec<ferrum_meta::Package>, ferrum_meta::MetaError> {
    with(&["field_service_memberships"])
}

async fn kit() -> &'static Kit {
    KIT.get_or_init(|| async {
        let apps = [
            app!("erp", ferrum_app_erp),
            App { id: "finance", packages: ferrum_finance::packages, register: ferrum_finance::register, reports: ferrum_finance::reports },
            App { id: "field-service", packages: with_memberships, register: ferrum_app_field_service::register, reports: ferrum_app_field_service::reports },
        ];
        Kit::boot(&database("FERRUM_FIELD_SERVICE_TEST_DATABASE_URL"), &apps).await
    })
    .await
}

fn n(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

/// The firm with Finance and a monthly plan at 50.00.
async fn world(slug: &str) -> (Shop, Uuid) {
    let shop = Shop::open_in(kit().await, &["field_service", "finance", "field_service_memberships"], slug).await;
    let gbp = uid(&shop.list(&shop.admin, "Currency", json!({"code": "GBP"})).await[0]);
    let plan = uid(
        &shop
            .insert(
                &shop.admin,
                "SubscriptionPlan",
                json!({"plan_name": "Boiler care", "item": shop.labour_item.to_string(), "currency": gbp.to_string(), "price": "50.00", "billing_interval": "Month"}),
            )
            .await,
    );
    (shop, plan)
}

/// A contract for Acme from yesterday for 300 days, with `extra`, submitted by the service manager.
async fn contract(shop: &Shop, extra: Value) -> ferrum_kernel::Result<Uuid> {
    let mut v = json!({"company": shop.company.to_string(), "customer": shop.acme.to_string(), "start_date": (today() - chrono::Duration::days(1)).to_string(),
                       "end_date": (today() + chrono::Duration::days(300)).to_string()});
    for (k, x) in extra.as_object().cloned().unwrap_or_default() {
        v[k] = x;
    }
    let c = uid(&shop.insert(&shop.manager, "ServiceContract", v).await);
    shop.k.submit(&shop.manager, "ServiceContract", c, None).await.map(|_| c)
}

async fn subscriptions(shop: &Shop) -> Vec<ferrum_kernel::Doc> {
    shop.list(&shop.admin, "Subscription", json!({"customer": shop.acme.to_string()})).await
}

/// A job on the contract: a 100.00 price-book task and a billable 20.00 expense, completed and invoiced. The invoice.
async fn invoiced(shop: &Shop) -> Value {
    let task =
        uid(&shop.insert(&shop.manager, "ServiceTask", json!({"task_name": "Annual service", "item": shop.labour_item.to_string(), "price": "100.00"})).await);
    let wo = shop.job(json!({})).await;
    shop.on_site(wo, 9).await;
    shop.update(
        &shop.alice_u,
        "ServiceWorkOrder",
        wo,
        json!({"tasks": [{"task": task.to_string(), "qty": "1"}], "expenses": [{"expense_type": "Parking", "amount": "20.00"}]}),
    )
    .await;
    shop.act(&shop.alice_u, "ServiceWorkOrder", wo, "complete", json!({})).await;
    let made = shop.act(&shop.manager, "ServiceWorkOrder", wo, "create_invoice", json!({})).await;
    Value::Object(shop.get("SalesInvoice", uid(&made["id"])).await)
}

/// The invoice's task line and expense line: (discount, amount, description).
fn task_and_expense(inv: &Value, expense_item: Uuid) -> ((Decimal, Decimal, String), (Decimal, Decimal)) {
    let items = inv["items"].as_array().unwrap();
    let expense = items.iter().find(|l| l["item"] == json!(expense_item.to_string())).expect("the expense line");
    let task = items.iter().find(|l| l["item"] != json!(expense_item.to_string())).expect("the task line");
    (
        (dec(&task["discount_percent"]), dec(&task["amount"]), task["description"].as_str().unwrap_or_default().to_string()),
        (dec(&expense["discount_percent"]), dec(&expense["amount"])),
    )
}

#[test]
fn a_membership_contract_starts_its_subscription_once() {
    run(async {
        let (shop, plan) = world("mb1").await;
        let c = contract(&shop, json!({"fsmb_plan": plan.to_string()})).await.expect("submitted");
        let subs = subscriptions(&shop).await;
        assert_eq!(subs.len(), 1);
        let sub = shop.get("Subscription", uid(&subs[0])).await;
        let contract = shop.get("ServiceContract", c).await;
        assert_eq!((sub["start_date"].clone(), sub["end_date"].clone()), (contract["start_date"].clone(), contract["end_date"].clone()));
        assert_eq!((sub["plans"][0]["plan"].clone(), dec(&sub["plans"][0]["qty"])), (json!(plan.to_string()), n("1")));
        assert_eq!(contract["fsmb_subscription"], sub["id"]);
        // Asked of Finance once, under the contract's key.
        let key = format!("field-service:contract:{c}");
        let mut tx = shop.k.db.tenant_tx(shop.ws.tenant).await.unwrap();
        let asked: i64 =
            sqlx::query_scalar("select count(*) from logic_effect where tenant_id = $1 and capability = 'finance.subscription.create' and effect_key = $2")
                .bind(shop.ws.tenant)
                .bind(&key)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(asked, 1, "{key}");
        // The submit again is refused, and no second subscription is made.
        assert!(shop.k.submit(&shop.manager, "ServiceContract", c, None).await.is_err());
        assert_eq!(subscriptions(&shop).await.len(), 1);
    });
}

#[test]
fn cancelling_the_contract_cancels_at_period_end() {
    run(async {
        let (shop, plan) = world("mb2").await;
        let c = contract(&shop, json!({"fsmb_plan": plan.to_string()})).await.expect("submitted");
        shop.k.cancel(&shop.manager, "ServiceContract", c, None).await.expect("cancelled");
        let sub = shop.get("Subscription", uid(&subscriptions(&shop).await[0])).await;
        assert_eq!((sub["cancel_at_period_end"].clone(), sub["status"].clone()), (json!(true), json!("Active")), "at the period's end, not at once: {sub:?}");
    });
}

#[test]
fn member_discount_applies_while_paid_up() {
    run(async {
        let (shop, plan) = world("mb3").await;
        contract(&shop, json!({"fsmb_plan": plan.to_string(), "fsmb_member_discount": "10"})).await.expect("submitted");
        let inv = invoiced(&shop).await;
        let ((disc, amount, desc), expense) = task_and_expense(&inv, shop.expense_item);
        assert_eq!((disc, amount), (n("10"), n("90")), "{desc}");
        assert!(desc.contains("member discount 10%"), "{desc}");
        assert_eq!(expense, (n("0"), n("20")), "expenses are untouched");
        assert_eq!(dec(&inv["net_total"]), n("110"));
    });
}

#[test]
fn a_lapsed_membership_gets_no_discount() {
    run(async {
        let (shop, plan) = world("mb4").await;
        let c = contract(&shop, json!({"fsmb_plan": plan.to_string(), "fsmb_member_discount": "10"})).await.expect("submitted");
        let sub = uid(&shop.get("ServiceContract", c).await["fsmb_subscription"]);
        // The status list: a cancelled subscription gives no discount.
        shop.exec("update e_subscription set status = 'Cancelled' where tenant_id = $1 and id = $2", sub).await;
        let inv = invoiced(&shop).await;
        let ((disc, amount, _), expense) = task_and_expense(&inv, shop.expense_item);
        assert_eq!(((disc, amount), expense), ((n("0"), n("100")), (n("0"), n("20"))));
        assert_eq!(dec(&inv["net_total"]), n("120"));
    });
}

#[test]
fn covered_lines_stay_free() {
    run(async {
        let (shop, plan) = world("mb5").await;
        contract(&shop, json!({"fsmb_plan": plan.to_string(), "fsmb_member_discount": "10", "covers_labour": true})).await.expect("submitted");
        let inv = invoiced(&shop).await;
        let ((disc, amount, desc), _) = task_and_expense(&inv, shop.expense_item);
        assert_eq!((disc, amount), (n("100"), n("0")));
        assert!(desc.contains("covered by contract") && !desc.contains("member discount"), "{desc}");
    });
}

#[test]
fn a_refused_subscription_refuses_the_submit() {
    run(async {
        let (shop, plan) = world("mb6").await;
        shop.update(&shop.admin, "SubscriptionPlan", plan, json!({"disabled": true})).await;
        let refused = contract(&shop, json!({"fsmb_plan": plan.to_string()})).await;
        assert!(refused.is_err(), "Finance refuses a disabled plan, and so the submit: {refused:?}");
        let drafts = shop.list(&shop.admin, "ServiceContract", json!({"customer": shop.acme.to_string()})).await;
        assert_eq!((drafts.len(), drafts[0]["docstatus"].clone(), drafts[0]["status"].clone()), (1, json!(0), json!("Draft")));
        assert!(subscriptions(&shop).await.is_empty());
    });
}

#[test]
fn without_finance_contracts_work_as_before() {
    run(async {
        let shop = Shop::open_in(kit().await, &["field_service"], "mb7").await;
        let entity = shop.admin.schema.entity("ServiceContract").unwrap();
        assert!(entity.field("fsmb_plan").is_none(), "no connector field");
        contract(&shop, json!({})).await.expect("a contract is submitted as before");
        let inv = invoiced(&shop).await;
        let ((disc, amount, desc), _) = task_and_expense(&inv, shop.expense_item);
        assert_eq!((disc, amount), (n("0"), n("100")));
        assert!(!desc.contains("member discount"), "{desc}");
    });
}
