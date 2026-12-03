//! The customer's portal role, `Service Customer` (S4-FS1): a customer's people see and file only what their own
//! address belongs to, and none of what staff keep for themselves (`FERRUM_FIELD_SERVICE_TEST_DATABASE_URL`, emptied
//! first; each test its own workspace).

mod common;
use common::*;
use serde_json::{Value, json};
use uuid::Uuid;

/// A work order for Acme with `email` as its contact, and one visit planned on it.
async fn job_for(shop: &Shop, email: &str, hour: u32) -> (Uuid, Uuid) {
    let wo = shop.job(json!({"contact_email": email, "contact_name": "Contact"})).await;
    let visit = shop
        .act(
            &shop.dispatcher,
            "ServiceWorkOrder",
            wo,
            "schedule",
            json!({"technician": shop.alice.to_string(), "start": iso(at(1, hour, 0)), "duration_minutes": 60}),
        )
        .await;
    (wo, uid(&visit["id"]))
}

fn ids(rows: &[ferrum_kernel::Doc]) -> Vec<Uuid> {
    let mut v: Vec<Uuid> = rows.iter().map(uid).collect();
    v.sort();
    v
}

fn hidden(doc: &ferrum_kernel::Doc, field: &str) -> bool {
    doc.get(field).is_none_or(Value::is_null)
}

#[test]
fn customer_sees_own_requests_work_orders_visits() {
    run(async {
        let shop = Shop::open("po1").await;
        let ann = shop.portal("ann@acme.test", &["Service Customer"]).await;
        let (wo, visit) = job_for(&shop, "ann@acme.test", 9).await;
        let (other_wo, other_visit) = job_for(&shop, "bea@beta.test", 11).await;
        let mine = shop
            .try_insert(&ann, "ServiceRequest", json!({"subject": "No heat", "contact_email": "ann@acme.test", "contact_name": "Ann"}))
            .await
            .expect("her own request");
        let theirs = shop.insert(&shop.dispatcher, "ServiceRequest", json!({"subject": "Leak", "contact_email": "bea@beta.test", "contact_name": "Bea"})).await;

        assert_eq!(ids(&shop.list(&ann, "ServiceWorkOrder", json!({})).await), vec![wo]);
        assert_eq!(ids(&shop.list(&ann, "ServiceAppointment", json!({})).await), vec![visit]);
        assert_eq!(ids(&shop.list(&ann, "ServiceRequest", json!({})).await), vec![uid(&mine)]);
        refused(shop.try_get(&ann, "ServiceWorkOrder", other_wo).await, "not found", "");
        refused(shop.try_get(&ann, "ServiceAppointment", other_visit).await, "not found", "");
        refused(shop.try_get(&ann, "ServiceRequest", uid(&theirs)).await, "not found", "");
    });
}

#[test]
fn two_customers_isolated() {
    run(async {
        let shop = Shop::open("po2").await;
        let ann = shop.portal("ann@acme.test", &["Service Customer"]).await;
        let bea = shop.portal("bea@beta.test", &["Service Customer"]).await;
        let (wo_a, visit_a) = job_for(&shop, "ann@acme.test", 9).await;
        let (wo_b, visit_b) = job_for(&shop, "bea@beta.test", 11).await;
        assert_eq!(ids(&shop.list(&ann, "ServiceWorkOrder", json!({})).await), vec![wo_a]);
        assert_eq!(ids(&shop.list(&bea, "ServiceWorkOrder", json!({})).await), vec![wo_b]);
        assert_eq!(ids(&shop.list(&ann, "ServiceAppointment", json!({})).await), vec![visit_a]);
        assert_eq!(ids(&shop.list(&bea, "ServiceAppointment", json!({})).await), vec![visit_b]);
        // Nobody reaches a record by changing it, either.
        refused(shop.try_update(&ann, "ServiceWorkOrder", wo_a, json!({"description": "Changed by the customer"})).await, "forbidden", "");
        refused(shop.try_act(&ann, "ServiceWorkOrder", wo_a, "cancel_work_order", json!({"reason": "x"})).await, "forbidden", "");
        refused(shop.try_update(&ann, "ServiceAppointment", visit_a, json!({"notes": "x"})).await, "forbidden", "");
    });
}

#[test]
fn cannot_create_for_another_address() {
    run(async {
        let shop = Shop::open("po3").await;
        let ann = shop.portal("ann@acme.test", &["Service Customer"]).await;
        refused(
            shop.try_insert(&ann, "ServiceRequest", json!({"subject": "For Bea", "contact_email": "bea@beta.test", "contact_name": "Ann"})).await,
            "forbidden",
            "",
        );
        assert!(shop.list(&shop.admin, "ServiceRequest", json!({"subject": "For Bea"})).await.is_empty());
        // She makes no work order, appointment or contract of her own.
        refused(
            shop.try_insert(
                &ann,
                "ServiceWorkOrder",
                json!({"company": shop.company.to_string(), "customer": shop.acme.to_string(), "contact_email": "ann@acme.test"}),
            )
            .await,
            "forbidden",
            "",
        );
    });
}

#[test]
fn what_staff_keep_is_not_shown() {
    run(async {
        let shop = Shop::open("po4").await;
        let ann = shop.portal("ann@acme.test", &["Service Customer"]).await;
        let (wo, visit) = job_for(&shop, "ann@acme.test", 9).await;
        shop.update(&shop.manager, "ServiceWorkOrder", wo, json!({"work_notes": "Customer owes us money"})).await;
        shop.update(&shop.dispatcher, "ServiceAppointment", visit, json!({"notes": "Gate code 1234"})).await;
        let seen = shop.try_get(&ann, "ServiceWorkOrder", wo).await.expect("her work order");
        assert_eq!(seen["description"], "No heat", "what she asked for is shown");
        for field in ["work_notes", "labour_cost", "parts_cost", "expense_total", "sla_status", "crew", "parts", "labour", "latitude"] {
            assert!(hidden(&seen, field), "{field} is not for the customer: {seen:?}");
        }
        let seen_visit = shop.try_get(&ann, "ServiceAppointment", visit).await.expect("her visit");
        assert!(hidden(&seen_visit, "notes") && hidden(&seen_visit, "technicians"), "{seen_visit:?}");
        let found = shop.list(&ann, "ServiceRequest", json!({})).await;
        assert!(found.iter().all(|r| hidden(r, "source_ip")));
    });
}

#[test]
fn every_portal_person_holds_it_without_being_given_it() {
    run(async {
        let shop = Shop::open("po5").await;
        let ann = shop.portal("ann@acme.test", &[]).await;
        let (wo, _) = job_for(&shop, "ann@acme.test", 9).await;
        assert_eq!(ids(&shop.list(&ann, "ServiceWorkOrder", json!({})).await), vec![wo]);
    });
}

#[test]
fn a_customers_contact_and_site_location_are_erased_on_request() {
    run(async {
        let shop = Shop::open("po6").await;
        let wo = shop
            .job(json!({"contact_email": "ann@acme.test", "contact_name": "Ann", "contact_phone": "+44 20 7946 0000", "site_address": "1 High Street", "latitude": "51.5", "longitude": "-0.12"}))
            .await;
        let req = shop
            .insert(&shop.dispatcher, "ServiceRequest", json!({"subject": "No heat", "contact_email": "ann@acme.test", "contact_name": "Ann", "site_address": "1 High Street", "latitude": "51.5", "longitude": "-0.12"}))
            .await;
        shop.k.erase_personal_data(&shop.admin, "ann@acme.test", "she asked").await.expect("erasure");
        let job = shop.get("ServiceWorkOrder", wo).await;
        let request = shop.get("ServiceRequest", uid(&req)).await;
        for (what, doc) in [("work order", &job), ("request", &request)] {
            for field in ["contact_name", "contact_email", "contact_phone", "site_address"] {
                assert!(doc.get(field).is_none_or(|v| v.is_null() || v.as_str() == Some("")), "{what}: {field} is erased: {doc:?}");
            }
            // The coordinates were 51.5, -0.12: the site's position goes with its address (platform N7).
            for field in ["latitude", "longitude"] {
                assert!(doc.get(field).is_none_or(Value::is_null), "{what}: {field} is erased: {doc:?}");
            }
        }
    });
}
