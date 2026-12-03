//! Field Service with Maps (`FERRUM_FIELD_SERVICE_TEST_DATABASE_URL`, emptied first; each test its own workspace): the
//! connector package beside Maps, ERP and a stand-in for the Mail app. An address is found once and a newer one wins,
//! typed coordinates are never overwritten, the day is planned and applied visit by visit, a technician shares their
//! position only themself, and the customer is given a link to follow them. Slice F1.

mod common;
#[path = "common/fake.rs"]
mod fake;

use common::*;
use fake::Fake;
use ferrum_kernel::{Ctx, HookRegistry, KernelSettings, Result, SiteRequest};
use ferrum_meta::{MetaError, Package};
use ferrum_testkit::run_jobs;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use tokio::sync::OnceCell;
use uuid::Uuid;

static KIT: OnceCell<Kit> = OnceCell::const_new();

fn nothing(_: &mut HookRegistry) {}

/// The Mail app's `Communication` as far as Field Service uses it.
fn mail() -> std::result::Result<Vec<Package>, MetaError> {
    let package = "package: comms\nversion: 0.0.0-test\nlabel: Mail stand-in\ndepends: [core]\n".to_string();
    let entity = r#"- name: Communication
  label: Communication
  kind: master
  title_field: subject
  fields:
    - {name: subject, type: data, max_length: 998}
    - {name: channel, type: select, options: [Email, SMS, Chat, Phone, Note, Meeting], default: Email, required: true}
    - {name: direction, type: select, options: [Sent, Received], default: Sent, required: true}
    - {name: recipients, type: text}
    - {name: content, type: text}
    - {name: reference_entity, type: data}
    - {name: reference_id, type: data}
"#;
    let files: BTreeMap<String, String> = [("package.yaml".to_string(), package), ("entities/mail.yaml".to_string(), entity.to_string())].into_iter().collect();
    Ok(vec![ferrum_meta::catalog::load_package_files(&files)?])
}

async fn kit() -> &'static Kit {
    KIT.get_or_init(|| async {
        let apps = [
            app!("erp", ferrum_app_erp),
            app!("maps", ferrum_app_maps),
            app!("field-service", ferrum_app_field_service),
            App { id: "mail", packages: mail, register: nothing, reports: Vec::new },
        ];
        let settings =
            KernelSettings { connection_hosts: vec!["127.0.0.1".into()], public_url: Some("https://ferrum.example.test".into()), ..Default::default() };
        Kit::boot_with(&database("FERRUM_FIELD_SERVICE_TEST_DATABASE_URL"), &apps, Vec::new(), settings).await
    })
    .await
}

/// A geocoder that places "Oak" at 51.60 and everything else at 51.70.
fn photon(path: &str, _: &str) -> (u16, String) {
    let lat = if path.contains("Oak") { 51.60 } else { 51.70 };
    (200, json!({"type": "FeatureCollection", "features": [{"type": "Feature", "geometry": {"type": "Point", "coordinates": [-0.10, lat]},
                                                          "properties": {"name": "Here", "housenumber": "1", "street": "Road", "city": "London", "countrycode": "GB"}}]}).to_string())
}

struct World {
    kit: &'static Kit,
    shop: Shop,
    manager: Ctx,
    fake: Fake,
}

const PACKAGES: [&str; 4] = ["field_service", "maps", "field_service_maps", "comms"];

async fn world(slug: &str) -> World {
    let kit = kit().await;
    let shop = Shop::open_in(kit, &PACKAGES, slug).await;
    let manager = shop.ws.user(&format!("mm@{slug}.test"), &["Maps Manager"]).await;
    let fake = Fake::start(photon).await;
    let maps = ferrum_app_maps::packages().expect("Maps' packages");
    let mut description = maps
        .iter()
        .find(|p| p.name() == "maps")
        .expect("maps")
        .manifest
        .connections
        .iter()
        .find(|c| c["name"] == "maps_photon")
        .expect("a geocoder")["description"]
        .clone();
    description["base"] = json!(fake.base());
    let input =
        serde_json::from_value(json!({"name": "maps_photon", "label": "maps_photon", "description": description, "enabled": true})).expect("a connection");
    kit.k.save_connection_def(&shop.admin, None, &input).await.expect("the geocoder");
    kit.k.insert(&manager, "MapSettings", obj(json!({"geocoder": "maps_photon"}))).await.expect("Maps' settings");
    World { kit, shop, manager, fake }
}

impl World {
    /// Maps' jobs run, then the events they told delivered (the connector's sink answers them).
    async fn settle(&self) {
        run_jobs(&self.kit.k).await;
        self.deliver().await;
    }

    /// Events delivered until none of the workspace's waits; if one does not go, what the table says of it is the failure.
    async fn deliver(&self) {
        let mut left = String::new();
        for _ in 0..400 {
            self.kit.k.dispatch_outbox_once().await.expect("dispatch");
            let mut tx = self.kit.k.db.tenant_tx(self.shop.ws.tenant).await.expect("a transaction");
            left = sqlx::query_scalar(
                "select coalesce(string_agg(id::text || ' ' || topic || ' attempts=' || attempts::text || ' dead=' || dead::text || ' avail=' || available_at::text || ' error=' || coalesce(last_error, '-'), '; '), '') \
                 from outbox where tenant_id = $1 and processed_at is null and not dead",
            )
            .bind(self.shop.ws.tenant)
            .fetch_one(&mut *tx)
            .await
            .expect("what is left");
            tx.commit().await.expect("commit");
            if left.is_empty() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("events not delivered: {left}");
    }

    async fn located(&self, entity: &str, id: Uuid) -> (Value, Option<f64>, Option<f64>) {
        let d = self.shop.get(entity, id).await;
        let n = |k: &str| d.get(k).and_then(Value::as_str).and_then(|t| t.parse::<f64>().ok());
        (d["fsm_located"].clone(), n("latitude"), n("longitude"))
    }

    async fn requests(&self) -> i64 {
        self.shop.count("select count(*) from e_map_request where tenant_id = $1 and $2::uuid is not null", Uuid::nil()).await
    }

    /// Maps' own record of whose phone it is and whether it shares, and the position it last said.
    async fn position(&self, tracker: Uuid, lat: f64, lng: f64) {
        let latest = json!({"lat": lat, "lng": lng, "at": chrono::Utc::now().to_rfc3339()});
        let mut tx = self.kit.k.db.tenant_tx(self.shop.ws.tenant).await.unwrap();
        sqlx::query("update e_location_tracker set latest = $3 where tenant_id = $1 and id = $2")
            .bind(self.shop.ws.tenant)
            .bind(tracker)
            .bind(latest)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    /// Alice switches her phone on, after reading the consent text; her tracker's id.
    async fn alice_shares(&self) -> Uuid {
        let version = self.shop.get("MapSettings", self.settings_of_maps().await).await["consent_version"].clone();
        self.shop.act(&self.shop.alice_u, "Technician", self.shop.alice, "share_location", json!({"on": true, "consent_version": version})).await;
        uid(&self.shop.get("Technician", self.shop.alice).await["fsm_tracker"])
    }

    async fn settings_of_maps(&self) -> Uuid {
        let rows = self.shop.list(&self.manager, "MapSettings", json!({})).await;
        uid(&rows[0]["id"])
    }

    async fn board(&self, who: &Ctx) -> Value {
        let site = self.kit.k.hooks.site("field_service").expect("the site is mounted").clone();
        let day = today().to_string();
        let req = SiteRequest {
            tenant: self.shop.ws.tenant,
            user: Some(who.clone()),
            method: "GET".into(),
            path: "/dispatch".into(),
            query: [("from".to_string(), json!(day))].into_iter().collect(),
            headers: Map::new(),
            body: vec![],
            client_ip: "203.0.113.7".into(),
        };
        serde_json::from_slice(&site.handle(&self.kit.k, req).await.expect("the board").body).unwrap()
    }

    fn capability(&self, action: &str) -> String {
        ["field_service_maps", "field_service"]
            .iter()
            .map(|p| format!("{p}.field_service_settings.{action}"))
            .find(|id| self.kit.k.capability(&self.shop.admin, id).is_ok())
            .unwrap_or_else(|| panic!("no operation {action} on the settings"))
    }

    async fn plan_day(&self, extra: Value) -> Result<Value> {
        let mut params = json!({"date": (today() + chrono::Duration::days(1)).to_string()});
        for (k, v) in extra.as_object().cloned().unwrap_or_default() {
            params[k] = v;
        }
        self.shop.try_act(&self.shop.dispatcher, "FieldServiceSettings", self.shop.settings, "plan_day", params).await
    }

    /// The plan, asked for until Maps has solved it.
    async fn solved(&self, plan: &str) -> Value {
        for _ in 0..6 {
            run_jobs(&self.kit.k).await;
            let r = self.shop.act(&self.shop.dispatcher, "FieldServiceSettings", self.shop.settings, "plan_result", json!({"plan": plan})).await;
            if r["status"] == "Done" || r["status"] == "Failed" {
                return r;
            }
        }
        panic!("the plan was not solved");
    }

    /// A job near Alice's home, in the north and needing gas.
    async fn job_at(&self, lat: &str, lng: &str) -> Uuid {
        self.shop
            .job(json!({"latitude": lat, "longitude": lng, "territory": self.shop.north.to_string(), "required_skills": [{"skill": self.shop.gas.to_string()}],
                        "estimated_duration_minutes": 45}))
            .await
    }
}

// ───────────────────────────── without the connector ─────────────────────────────

#[test]
fn without_the_connector_board_suggest_and_tracking_are_as_today() {
    run(async {
        let kit = kit().await;
        // Maps is installed in the server, but this workspace did not take the connector.
        let shop = Shop::open_in(kit, &["field_service", "comms"], "nocon").await;
        let wo = shop.job(json!({"site_address": "1 Oak Road, London"})).await;
        let d = shop.get("ServiceWorkOrder", wo).await;
        assert!(d.get("fsm_located").is_none(), "no connector field: {d:?}");
        assert!(d["latitude"].is_null(), "nothing looked the address up");
        let w = World { kit, manager: shop.admin.clone(), fake: Fake::start(photon).await, shop };
        let board = w.board(&w.shop.dispatcher).await;
        assert!(board.get("positions").is_none(), "no positions key without the connector: the screen hides its map toggle");
        assert!(board["technicians"].is_array() && board["unscheduled"].is_array());
        // Setting off and arriving work as they did.
        let appt = w.shop.on_site(wo, 9).await;
        assert!(w.shop.get("ServiceAppointment", appt).await.get("fsm_share").is_none());
    });
}

// ───────────────────────────── A. finding an address ─────────────────────────────

#[test]
fn a_saved_address_queues_one_geocode_and_its_result_lands() {
    run(async {
        let w = world("geo1").await;
        let wo = w.shop.job(json!({"site_address": "1 Oak Road, London"})).await;
        let (state, lat, _) = w.located("ServiceWorkOrder", wo).await;
        assert_eq!((state, lat), (json!("Pending"), None), "nothing is asked inside the save: the answer comes later");
        assert_eq!(w.fake.hits(), 0);
        w.settle().await;
        let (state, lat, lng) = w.located("ServiceWorkOrder", wo).await;
        assert_eq!((state, lat, lng), (json!("Located"), Some(51.6), Some(-0.1)));
        // Saved again with the same address and told again: one question, one answer.
        w.shop.update(&w.shop.dispatcher, "ServiceWorkOrder", wo, json!({"description": "Still no heat"})).await;
        w.settle().await;
        assert_eq!((w.requests().await, w.fake.hits()), (1, 1));
    });
}

#[test]
fn a_stale_geocode_does_not_overwrite_a_newer_address() {
    run(async {
        let w = world("geo2").await;
        let wo = w.shop.job(json!({"site_address": "1 Oak Road, London"})).await;
        let first = w.shop.get("ServiceWorkOrder", wo).await["fsm_geocode_request"].clone();
        // The address is corrected before the first answer came: the second question is the one that counts.
        w.shop.update(&w.shop.dispatcher, "ServiceWorkOrder", wo, json!({"site_address": "2 Elm Street, London"})).await;
        assert_ne!(w.shop.get("ServiceWorkOrder", wo).await["fsm_geocode_request"], first);
        // Both questions are answered; the older answer is told after the newer one (what at-least-once delivery may do).
        run_jobs(&w.kit.k).await;
        let older = first.as_str().expect("the first request").parse::<Uuid>().expect("an id");
        w.shop.exec("update outbox set available_at = now() + interval '1 hour' where tenant_id = $1 and topic = 'maps.request.done' and payload->>'request' = $2::uuid::text", older).await;
        for _ in 0..40 {
            w.kit.k.dispatch_outbox_once().await.expect("dispatch");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let (state, lat, _) = w.located("ServiceWorkOrder", wo).await;
        assert_eq!((state, lat), (json!("Located"), Some(51.7)), "Elm, the address now, answered 51.7");
        w.shop
            .exec("update outbox set available_at = now() where tenant_id = $1 and topic = 'maps.request.done' and payload->>'request' = $2::uuid::text", older)
            .await;
        w.deliver().await;
        assert_eq!(w.located("ServiceWorkOrder", wo).await.1, Some(51.7), "Oak's older answer (51.6) did not move the pin");
        assert_eq!(w.requests().await, 2);
    });
}

#[test]
fn typed_coordinates_are_never_overwritten() {
    run(async {
        let w = world("geo3").await;
        let wo = w.shop.job(json!({"site_address": "1 Oak Road, London", "latitude": "51.40", "longitude": "-0.20"})).await;
        w.settle().await;
        let (state, lat, lng) = w.located("ServiceWorkOrder", wo).await;
        assert_eq!((state, lat, lng), (Value::Null, Some(51.4), Some(-0.2)), "typed with the address: nothing asked");
        w.shop.update(&w.shop.dispatcher, "ServiceWorkOrder", wo, json!({"site_address": "2 Elm Street, London"})).await;
        w.settle().await;
        assert_eq!((w.requests().await, w.located("ServiceWorkOrder", wo).await.1), (0, Some(51.4)), "a new address does not move a pin a person set");
        // A pin Maps placed, then dragged by a person, is theirs from then on.
        let other = w.shop.job(json!({"site_address": "1 Oak Road, London"})).await;
        w.settle().await;
        assert_eq!(w.located("ServiceWorkOrder", other).await.0, json!("Located"));
        w.shop.update(&w.shop.dispatcher, "ServiceWorkOrder", other, json!({"latitude": "51.55", "longitude": "-0.15"})).await;
        assert_eq!(w.located("ServiceWorkOrder", other).await.0, Value::Null, "dragged: typed by a person");
        w.shop.update(&w.shop.dispatcher, "ServiceWorkOrder", other, json!({"site_address": "3 Pine Lane, London"})).await;
        w.settle().await;
        assert_eq!(w.located("ServiceWorkOrder", other).await.1, Some(51.55));
    });
}

#[test]
fn maps_disabled_leaves_saves_working() {
    run(async {
        let w = world("geo4").await;
        // The switch is off: the address is not looked up, and the save is no worse for it.
        w.shop.update(&w.shop.manager, "FieldServiceSettings", w.shop.settings, json!({"fsm_geocode": false})).await;
        let wo = w.shop.job(json!({"site_address": "1 Oak Road, London"})).await;
        assert_eq!(w.located("ServiceWorkOrder", wo).await.0, Value::Null);
        assert_eq!(w.requests().await, 0);
        // On again, but Maps has no geocoder chosen: the save works, the address is said not to be found, and nothing moves.
        w.shop.update(&w.shop.manager, "FieldServiceSettings", w.shop.settings, json!({"fsm_geocode": true})).await;
        w.kit.k.update(&w.manager, "MapSettings", w.settings_of_maps().await, obj(json!({"geocoder": null})), None).await.expect("no geocoder");
        let again = w.shop.job(json!({"site_address": "9 Oak Road, London"})).await;
        w.settle().await;
        assert_eq!(w.located("ServiceWorkOrder", again).await, (json!("Not Found"), None, None));
        assert_eq!(w.fake.hits(), 0);
    });
}

// ───────────────────────────── B. planning the day ─────────────────────────────

#[test]
fn plan_day_builds_shifts_breaks_skills_and_bound_bookings() {
    run(async {
        let w = world("plan1").await;
        let booked = w.job_at("51.51", "-0.11").await;
        w.shop
            .act(
                &w.shop.dispatcher,
                "ServiceWorkOrder",
                booked,
                "schedule",
                json!({"technician": w.shop.alice.to_string(), "start": iso(at(1, 10, 0)), "duration_minutes": 60}),
            )
            .await;
        let near = w.job_at("51.52", "-0.10").await;
        let far = w.job_at("51.79", "-0.13").await;
        let nowhere = w.shop.job(json!({})).await;
        let made = w.plan_day(json!({})).await.expect("planned");
        assert_eq!((made["jobs"].clone(), made["technicians"].clone()), (json!(2), json!(2)));
        assert!(made["skipped"].as_array().unwrap().iter().any(|s| s["work_order"] == json!(nowhere.to_string()) && s["reason"] == "no place"), "{made}");
        let plan = w.shop.get("RoutePlan", uid(&made["plan"])).await;
        let problem = &plan["problem"];
        let vehicles = problem["vehicles"].as_array().unwrap();
        assert_eq!(vehicles.len(), 2);
        let alice = vehicles.iter().find(|v| v["ref"] == json!(w.shop.alice.to_string())).expect("Alice's vehicle");
        assert_eq!(
            (alice["start"].clone(), alice["end"].clone()),
            (json!({"lat": 51.5, "lng": -0.12}), json!({"lat": 51.5, "lng": -0.12})),
            "she starts and ends at home"
        );
        assert_eq!(alice["breaks"][0]["minutes"], json!(30));
        let skills: Vec<&str> = alice["skills"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert!(skills.contains(&w.shop.gas.to_string().as_str()) && skills.contains(&format!("territory:{}", w.shop.north).as_str()), "{skills:?}");
        // Work waiting is a job with its needs; the visit already booked is a job bound to Alice, in exactly its slot.
        let jobs = problem["jobs"].as_array().unwrap();
        let job = |wo: Uuid| jobs.iter().find(|j| j["ref"] == json!(wo.to_string()));
        assert!(job(near).is_some() && job(far).is_some() && job(nowhere).is_none());
        assert_eq!(job(near).unwrap()["minutes"], json!(45));
        let appointment = uid(&w.shop.get("ServiceWorkOrder", booked).await["current_appointment"]);
        let bound = job(appointment).expect("the booked visit");
        assert_eq!(bound["vehicle"], json!(w.shop.alice.to_string()));
        assert_eq!(bound["minutes"], json!(60));
        // Nothing to plan is said, and makes nothing.
        let before = w.requests().await;
        let empty = w
            .shop
            .try_act(
                &w.shop.dispatcher,
                "FieldServiceSettings",
                w.shop.settings,
                "plan_day",
                json!({"date": (today() + chrono::Duration::days(1)).to_string(), "territory": Uuid::new_v4().to_string()}),
            )
            .await;
        assert!(empty.is_err(), "{empty:?}");
        assert_eq!(w.requests().await, before);
    });
}

#[test]
fn only_a_dispatcher_plans_and_applies() {
    run(async {
        let w = world("plan2").await;
        w.job_at("51.52", "-0.10").await;
        for who in [&w.shop.alice_u, &w.shop.bob_u] {
            let r = w.shop.try_act(who, "FieldServiceSettings", w.shop.settings, "plan_day", json!({"date": today().to_string()})).await;
            assert!(r.is_err(), "{r:?}");
        }
        let made = w.plan_day(json!({})).await.expect("planned");
        let plan = made["plan"].as_str().unwrap().to_string();
        for action in ["plan_result", "apply_plan"] {
            let r = w.shop.try_act(&w.shop.alice_u, "FieldServiceSettings", w.shop.settings, action, json!({"plan": plan})).await;
            assert!(r.is_err(), "{action}: {r:?}");
        }
        // A plan Maps holds for something else (another app's) is not shown, nor applied.
        let plan_id: Uuid = plan.parse().expect("a plan id");
        let own = w.shop.try_act(&w.shop.dispatcher, "FieldServiceSettings", w.shop.settings, "plan_result", json!({"plan": plan})).await;
        assert!(own.is_ok(), "its own plan is shown: {own:?}");
        w.shop.exec("update e_route_plan set subject_entity = 'Trip' where tenant_id = $1 and id = $2", plan_id).await;
        for action in ["plan_result", "apply_plan"] {
            let r = w.shop.try_act(&w.shop.dispatcher, "FieldServiceSettings", w.shop.settings, action, json!({"plan": plan})).await;
            assert!(r.is_err(), "{action}: {r:?}");
        }
    });
}

#[test]
fn apply_plan_schedules_and_reports_conflicts_without_double_booking() {
    run(async {
        let w = world("plan3").await;
        let one = w.job_at("51.52", "-0.10").await;
        let two = w.job_at("51.78", "-0.12").await;
        let made = w.plan_day(json!({})).await.expect("planned");
        let plan = made["plan"].as_str().unwrap().to_string();
        let shown = w.solved(&plan).await;
        assert_eq!(shown["status"], "Done", "{shown}");
        let placed: usize = shown["routes"].as_array().unwrap().iter().map(|r| r["stops"].as_array().unwrap().len()).sum();
        assert_eq!(placed, 2, "{shown}");
        // Both are off the whole day after the plan was made: whatever the plan gave them is a conflict, not a double booking.
        for tech in [w.shop.alice, w.shop.bob] {
            w.shop
                .insert(
                    &w.shop.dispatcher,
                    "TechnicianTimeOff",
                    json!({"technician": tech.to_string(), "reason": "Leave", "from_time": iso(at(1, 0, 0)), "to_time": iso(at(2, 0, 0))}),
                )
                .await;
        }
        let applied = w.shop.act(&w.shop.dispatcher, "FieldServiceSettings", w.shop.settings, "apply_plan", json!({"plan": plan})).await;
        assert_eq!(applied["scheduled"], json!([]), "{applied}");
        let conflicts = applied["conflicts"].as_array().unwrap();
        assert_eq!(conflicts.len(), 2, "{applied}");
        assert!(conflicts.iter().all(|c| c["reason"].as_str().is_some_and(|r| r.contains("off"))), "{applied}");
        for wo in [one, two] {
            assert_eq!(w.shop.get("ServiceWorkOrder", wo).await["status"], "New", "{wo} is left as it was");
        }
        // Asking for the same day again, nothing having changed, is the same plan (one key).
        let other = w.plan_day(json!({})).await.expect("planned again")["plan"].as_str().unwrap().to_string();
        assert_eq!(other, plan, "the same problem is the same plan");
    });
}

#[test]
fn apply_plan_twice_with_one_key_schedules_once() {
    run(async {
        let w = world("plan4").await;
        w.job_at("51.52", "-0.10").await;
        w.job_at("51.78", "-0.12").await;
        let plan = w.plan_day(json!({})).await.expect("planned")["plan"].as_str().unwrap().to_string();
        assert_eq!(w.solved(&plan).await["status"], "Done");
        let cap = w.capability("apply_plan");
        let apply = || w.shop.invoke(&w.shop.dispatcher, &cap, json!({"id": w.shop.settings, "params": {"plan": plan}}), Some("apply-1"));
        let (first, second) = (apply().await.expect("applied"), apply().await.expect("answered again"));
        assert!(!first.repeated && second.repeated, "{first:?} {second:?}");
        assert_eq!(first.result, second.result);
        let visits = w.shop.count("select count(*) from e_service_appointment where tenant_id = $1 and $2::uuid is not null", Uuid::nil()).await;
        assert_eq!(visits as usize, first.result["scheduled"].as_array().unwrap().len(), "one visit for each work order placed, once");
    });
}

#[test]
fn apply_skips_work_orders_changed_since_the_plan() {
    run(async {
        let w = world("plan5").await;
        let one = w.job_at("51.52", "-0.10").await;
        let two = w.job_at("51.78", "-0.12").await;
        let plan = w.plan_day(json!({})).await.expect("planned")["plan"].as_str().unwrap().to_string();
        assert_eq!(w.solved(&plan).await["status"], "Done");
        // One work order is cancelled, the other changed, after the plan was made.
        w.shop.act(&w.shop.dispatcher, "ServiceWorkOrder", one, "cancel_work_order", json!({})).await;
        w.shop.update(&w.shop.dispatcher, "ServiceWorkOrder", two, json!({"description": "Now it is the boiler"})).await;
        let applied = w.shop.act(&w.shop.dispatcher, "FieldServiceSettings", w.shop.settings, "apply_plan", json!({"plan": plan})).await;
        assert_eq!(applied["scheduled"], json!([]), "{applied}");
        assert_eq!(applied["changed"].as_array().unwrap().len(), 2, "{applied}");
        assert_eq!(w.shop.get("ServiceWorkOrder", two).await["status"], "New");
    });
}

// ───────────────────────────── C. sharing a position, D. on the way ─────────────────────────────

#[test]
fn only_the_technician_switches_their_sharing() {
    run(async {
        let w = world("share1").await;
        let version = w.shop.get("MapSettings", w.settings_of_maps().await).await["consent_version"].clone();
        for who in [&w.shop.bob_u, &w.shop.dispatcher, &w.shop.manager] {
            let r = w.shop.try_act(who, "Technician", w.shop.alice, "share_location", json!({"on": true, "consent_version": version})).await;
            assert!(r.is_err(), "{r:?}");
        }
        assert!(w.shop.get("Technician", w.shop.alice).await["fsm_tracker"].is_null(), "no one made Alice's tracker for her");
        // Her own switch needs the text she read.
        let unread = w.shop.try_act(&w.shop.alice_u, "Technician", w.shop.alice, "share_location", json!({"on": true})).await;
        assert!(unread.is_err(), "{unread:?}");
        let done = w.shop.act(&w.shop.alice_u, "Technician", w.shop.alice, "share_location", json!({"on": true, "consent_version": version})).await;
        assert_eq!(done["sharing"], "On");
        let tracker = uid(&w.shop.get("Technician", w.shop.alice).await["fsm_tracker"]);
        let off = w.shop.act(&w.shop.alice_u, "Technician", w.shop.alice, "share_location", json!({"on": false})).await;
        assert_eq!(off["sharing"], "Off");
        assert_eq!(uid(&w.shop.get("Technician", w.shop.alice).await["fsm_tracker"]), tracker, "the same tracker is switched again");
    });
}

#[test]
fn the_board_shows_positions_to_dispatchers_and_not_to_technicians() {
    run(async {
        let w = world("share2").await;
        let tracker = w.alice_shares().await;
        w.position(tracker, 51.51, -0.13).await;
        let seen = w.board(&w.shop.dispatcher).await;
        let list = seen["positions"].as_array().expect("a positions list");
        assert_eq!(list.len(), 1, "{seen}");
        assert_eq!(list[0]["technician"], json!(w.shop.alice.to_string()));
        assert_eq!((list[0]["lat"].as_f64(), list[0]["lng"].as_f64()), (Some(51.51), Some(-0.13)));
        assert_eq!(list[0].as_object().unwrap().len(), 4, "where and when, nothing else of the tracker: {list:?}");
        let own = w.board(&w.shop.bob_u).await;
        assert!(own.get("positions").is_none(), "a technician's board has no positions: {own}");
        let theirs = w.board(&w.shop.alice_u).await;
        assert!(theirs.get("positions").is_none(), "{theirs}");
    });
}

/// The email's body for the work order, if one was queued.
async fn emails(w: &World, wo: Uuid) -> Vec<String> {
    w.shop
        .list(&w.shop.admin, "Communication", json!({"reference_id": wo.to_string()}))
        .await
        .into_iter()
        .map(|c| format!("{} {}", c["subject"].as_str().unwrap_or_default(), c["content"].as_str().unwrap_or_default()))
        .collect()
}

#[test]
fn start_travel_opens_a_share_and_the_email_carries_the_link() {
    run(async {
        let w = world("travel1").await;
        let tracker = w.alice_shares().await;
        w.position(tracker, 51.55, -0.12).await;
        let wo = w.shop.job(json!({"latitude": "51.52", "longitude": "-0.10", "contact_email": "pat@acme.test"})).await;
        let booked = w
            .shop
            .act(
                &w.shop.dispatcher,
                "ServiceWorkOrder",
                wo,
                "schedule",
                json!({"technician": w.shop.alice.to_string(), "start": iso(at(1, 9, 0)), "duration_minutes": 60}),
            )
            .await;
        let appt = uid(&booked["id"]);
        w.shop.act(&w.shop.dispatcher, "ServiceWorkOrder", wo, "dispatch", json!({})).await;
        w.shop.act(&w.shop.alice_u, "ServiceWorkOrder", wo, "start_travel", json!({})).await;
        let a = w.shop.get("ServiceAppointment", appt).await;
        let link = a["fsm_share_link"].as_str().expect("a link").to_string();
        assert!(link.starts_with("https://ferrum.example.test/maps/s/travel1/"), "{link}");
        assert!(emails(&w, wo).await.iter().any(|m| m.contains("on the way") && m.contains(&link)), "{:?}", emails(&w, wo).await);
        // Once per visit: setting off again makes no second share.
        let shares = || w.shop.count("select count(*) from e_location_share where tenant_id = $1 and $2::uuid is not null", Uuid::nil());
        assert_eq!(shares().await, 1);
        // Maps' upkeep tells an arrival time; it lands on the appointment and on the customer's tracking page.
        ferrum_app_maps::maintenance(&w.kit.k, w.shop.ws.tenant).await.expect("Maps' upkeep");
        w.deliver().await;
        let a = w.shop.get("ServiceAppointment", appt).await;
        assert!(a["fsm_eta"].is_string() && a["fsm_eta_source"].is_string(), "{a:?}");
        // Arriving ends the share: its link opens nothing any more.
        w.shop.act(&w.shop.alice_u, "ServiceWorkOrder", wo, "arrive", json!({})).await;
        let share = uid(&w.shop.get("ServiceAppointment", appt).await["fsm_share"]);
        let status = w.shop.get("LocationShare", share).await["status"].clone();
        assert_eq!(status, "Ended");
    });
}

#[test]
fn a_technician_who_is_not_sharing_gets_todays_email() {
    run(async {
        let w = world("travel2").await;
        let wo = w.shop.job(json!({"latitude": "51.52", "longitude": "-0.10", "contact_email": "pat@acme.test"})).await;
        w.shop
            .act(
                &w.shop.dispatcher,
                "ServiceWorkOrder",
                wo,
                "schedule",
                json!({"technician": w.shop.alice.to_string(), "start": iso(at(1, 9, 0)), "duration_minutes": 60}),
            )
            .await;
        w.shop.act(&w.shop.dispatcher, "ServiceWorkOrder", wo, "dispatch", json!({})).await;
        w.shop.act(&w.shop.alice_u, "ServiceWorkOrder", wo, "start_travel", json!({})).await;
        let mails = emails(&w, wo).await;
        assert!(mails.iter().any(|m| m.contains("on the way")) && !mails.iter().any(|m| m.contains("/maps/s/")), "{mails:?}");
    });
}

#[test]
fn cancelling_a_visit_ends_its_share() {
    run(async {
        let w = world("travel3").await;
        let tracker = w.alice_shares().await;
        w.position(tracker, 51.55, -0.12).await;
        let wo = w.shop.job(json!({"latitude": "51.52", "longitude": "-0.10"})).await;
        let booked = w
            .shop
            .act(
                &w.shop.dispatcher,
                "ServiceWorkOrder",
                wo,
                "schedule",
                json!({"technician": w.shop.alice.to_string(), "start": iso(at(1, 9, 0)), "duration_minutes": 60}),
            )
            .await;
        w.shop.act(&w.shop.dispatcher, "ServiceWorkOrder", wo, "dispatch", json!({})).await;
        w.shop.act(&w.shop.alice_u, "ServiceWorkOrder", wo, "start_travel", json!({})).await;
        let share = uid(&w.shop.get("ServiceAppointment", uid(&booked["id"])).await["fsm_share"]);
        assert_eq!(w.shop.get("LocationShare", share).await["status"], "Active");
        w.shop.act(&w.shop.dispatcher, "ServiceWorkOrder", wo, "cancel_work_order", json!({})).await;
        assert_eq!(w.shop.get("LocationShare", share).await["status"], "Ended");
    });
}
