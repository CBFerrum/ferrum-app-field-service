//! Follow-up work orders (`FERRUM_FIELD_SERVICE_TEST_DATABASE_URL`, emptied first; each test its own workspace): made
//! from a job on site or done, carrying its customer and site, once per key, by its crew or a dispatcher.

mod common;
use chrono::{DateTime, Duration, Utc};
use common::*;
use serde_json::{Value, json};
use uuid::Uuid;

const ID: &str = "field_service.service_work_order.create_follow_up";

/// A job for Acme at its site, needing gas, worked by Alice and completed.
async fn done_job(shop: &Shop, hour: u32) -> Uuid {
    let wo = shop
        .job(json!({"contact_name": "Pat", "contact_email": "pat@acme.test", "contact_phone": "+44 20 7946 0001", "site_address": "1 High St",
                    "latitude": "51.55", "longitude": "-0.12", "territory": shop.north.to_string(), "work_type": "Repair", "priority": "High",
                    "required_skills": [{"skill": shop.gas.to_string()}]}))
        .await;
    shop.completed(wo, hour).await;
    wo
}

fn follow(description: &str) -> Value {
    json!({"description": description})
}

#[test]
fn a_follow_up_carries_the_job() {
    run(async {
        let shop = Shop::open("fu1").await;
        let job = done_job(&shop, 9).await;
        let made = shop.act(&shop.dispatcher, "ServiceWorkOrder", job, "create_follow_up", follow("Fit the new pump")).await;
        assert_eq!(made["entity"], json!("ServiceWorkOrder"));
        let (j, f) = (shop.get("ServiceWorkOrder", job).await, shop.get("ServiceWorkOrder", uid(&made["id"])).await);
        for field in ["company", "customer", "contact_name", "contact_email", "contact_phone", "site_address", "latitude", "longitude", "territory"] {
            assert_eq!(f[field], j[field], "{field}");
        }
        assert_eq!(f["required_skills"][0]["skill"], json!(shop.gas.to_string()));
        assert_eq!(
            (f["description"].clone(), f["parent_work_order"].clone(), f["status"].clone()),
            (json!("Fit the new pump"), json!(job.to_string()), json!("New"))
        );
        let reported = DateTime::parse_from_rfc3339(f["reported_at"].as_str().unwrap()).unwrap().with_timezone(&Utc);
        assert!(Utc::now() - reported < Duration::minutes(1), "its service level counts from now");
        for table in ["checklist", "parts", "labour", "expenses"] {
            assert!(f[table].as_array().is_none_or(Vec::is_empty), "{table}: {}", f[table]);
        }
    });
}

#[test]
fn it_takes_the_jobs_type_and_priority_unless_told() {
    run(async {
        let shop = Shop::open("fu2").await;
        let job = done_job(&shop, 9).await;
        let same = shop.act(&shop.dispatcher, "ServiceWorkOrder", job, "create_follow_up", follow("Check again")).await;
        let f = shop.get("ServiceWorkOrder", uid(&same["id"])).await;
        assert_eq!((f["work_type"].clone(), f["priority"].clone()), (json!("Repair"), json!("High")));
        let told = shop
            .act(&shop.dispatcher, "ServiceWorkOrder", job, "create_follow_up", json!({"description": "Inspect", "work_type": "Inspection", "priority": "Low"}))
            .await;
        let f = shop.get("ServiceWorkOrder", uid(&told["id"])).await;
        assert_eq!((f["work_type"].clone(), f["priority"].clone()), (json!("Inspection"), json!("Low")));
    });
}

#[test]
fn a_technician_on_the_crew_can() {
    run(async {
        let shop = Shop::open("fu3").await;
        let job = shop.job(json!({})).await;
        shop.on_site(job, 9).await;
        let made = shop.act(&shop.alice_u, "ServiceWorkOrder", job, "create_follow_up", follow("Bring a ladder")).await;
        assert!(made["number"].is_string());
        // Made in her name, so she reads it as its maker (her rule's if_owner); it has no crew until it is planned.
        let f = shop.get("ServiceWorkOrder", uid(&made["id"])).await;
        assert_eq!(f["created_by"], json!(shop.alice_u.user.to_string()), "made in her name");
        assert!(f["crew"].as_array().is_none_or(Vec::is_empty));
    });
}

#[test]
fn a_technician_off_the_crew_cannot() {
    run(async {
        let shop = Shop::open("fu4").await;
        let job = shop.job(json!({})).await;
        shop.on_site(job, 9).await;
        let orders = "select count(*) from e_service_work_order where tenant_id = $1 and $2::uuid is not null";
        let before = shop.count(orders, job).await;
        let r = shop.try_act(&shop.bob_u, "ServiceWorkOrder", job, "create_follow_up", follow("Not mine")).await;
        assert!(r.is_err(), "{r:?}");
        assert_eq!(shop.count(orders, job).await, before, "nothing made");
    });
}

/// The crew guard is the only thing that decides here: the planner may change every work order (so the platform lets the
/// action through), is neither a dispatcher nor a service manager, and is not on this job's crew.
#[test]
fn someone_who_may_change_the_job_but_is_not_on_its_crew_cannot() {
    run(async {
        let shop = Shop::open("fu4b").await;
        shop.role(
            "Field Planner",
            json!([
                {"entity": "ServiceWorkOrder", "read": true, "write": true, "submit": true, "read_groups": ["planning"], "write_groups": ["planning"]},
                {"entity": "Customer", "read": true}, {"entity": "Company", "read": true},
            ]),
        )
        .await;
        let planner = shop.ws.user(&format!("planner@{}.test", shop.slug), &["Field Planner"]).await;
        let job = shop.job(json!({})).await;
        shop.on_site(job, 9).await;
        let orders = "select count(*) from e_service_work_order where tenant_id = $1 and $2::uuid is not null";
        let before = shop.count(orders, job).await;
        refused(shop.try_act(&planner, "ServiceWorkOrder", job, "create_follow_up", follow("Not on the crew")).await, "forbidden", "not assigned");
        assert_eq!(shop.count(orders, job).await, before, "nothing made");
    });
}

#[test]
fn not_from_a_new_or_cancelled_job() {
    run(async {
        let shop = Shop::open("fu5").await;
        let job = shop.job(json!({})).await;
        refused(shop.try_act(&shop.dispatcher, "ServiceWorkOrder", job, "create_follow_up", follow("Too soon")).await, "invalid", "not available");
        shop.act(&shop.dispatcher, "ServiceWorkOrder", job, "cancel_work_order", json!({})).await;
        refused(shop.try_act(&shop.dispatcher, "ServiceWorkOrder", job, "create_follow_up", follow("Too late")).await, "invalid", "not available");
    });
}

#[test]
fn a_follow_up_sent_twice_under_one_key_is_one() {
    run(async {
        let shop = Shop::open("fu6").await;
        let job = done_job(&shop, 9).await;
        let send = || shop.invoke(&shop.dispatcher, ID, json!({"id": job, "params": follow("Once")}), Some("f1"));
        let (first, second) = (send().await.expect("made"), send().await.expect("the same answer"));
        // A repeat answers the follow-up the first made (the gate gives the record back, the first answer gave its id).
        assert!(!first.repeated && second.repeated && first.result["id"] == second.result["id"], "{first:?} then {second:?}");
        let made = shop.list(&shop.dispatcher, "ServiceWorkOrder", json!({"parent_work_order": job.to_string()})).await;
        assert_eq!(made.len(), 1);
    });
}

#[test]
fn the_job_is_not_changed() {
    run(async {
        let shop = Shop::open("fu7").await;
        let job = done_job(&shop, 9).await;
        let before = shop.get("ServiceWorkOrder", job).await;
        shop.act(&shop.dispatcher, "ServiceWorkOrder", job, "create_follow_up", follow("Later")).await;
        let after = shop.get("ServiceWorkOrder", job).await;
        assert_eq!((after["version"].clone(), after["status"].clone()), (before["version"].clone(), before["status"].clone()));
    });
}

#[test]
fn the_operation_says_what_done_means() {
    run(async {
        let shop = Shop::open("fu8").await;
        let c = shop.k.capability(&shop.admin, ID).expect("in the catalog");
        assert!(c.completion.contains("follows"), "{}", c.completion);
        assert_eq!(c.output["properties"]["id"]["x-ferrum-link"], json!("ServiceWorkOrder"));
    });
}
