//! Field Service: service requests, work orders, technician scheduling and dispatch, parts and
//! time, checklists, signatures and invoicing.
//!
//! * Setup: `FieldServiceSettings`, `ServiceTerritory`, `ServiceSkill`, `Technician`,
//!   `ServiceChecklistTemplate` and the installed base, `CustomerEquipment`.
//! * `ServiceRequest` (staff, helpdesk, public endpoint) becomes a `ServiceWorkOrder`. A work
//!   order's status follows its `ServiceAppointment`s (scheduled, dispatched, en route, on site);
//!   completing it is submitting it: required checklist items and the customer's signature are
//!   checked, its parts leave stock on a Material Issue, and it is frozen. It is invoiced once.
//! * Appointments reserve technicians' time; an exclusion constraint makes double booking
//!   impossible even under concurrent requests.
//! * `ServiceContract`s set response and resolution times and coverage, and maintenance creates
//!   their planned work orders exactly once per visit.
//! * The `field_service` site serves the dispatch board and the customers' request and tracking
//!   endpoints; see `packages/field_service/README.md`.

mod appointment;
mod contract;
mod dispatch;
mod erp;
mod inspection;
mod invoice;
mod logic;
mod maps;
mod memberships;
mod notify;
mod payments;
mod reports;
mod request;
mod setup;
mod signoff;
mod site;
mod timeoff;
mod work_order;

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use ferrum_domain::reports::ReportSource;
use ferrum_domain::util::{get, s, sys};
use ferrum_kernel::{Ctx, Doc, Error, Filter, HookCtx, HookRegistry, Kernel, Result, Tx, store};
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

/// Registers this app's document hooks and its site. Call it inside the platform's registration of
/// the app, `hooks.app("field-service", …)`: it takes its own vault handle there, which signs the
/// customers' tracking links (`notify.rs`). The Sales Invoice hook does nothing for tenants without
/// the package.
pub fn register(hooks: &mut HookRegistry) {
    let site: Arc<dyn ferrum_kernel::Site> = Arc::new(site::FieldServiceSite);
    notify::remember(&site, hooks.vault());
    hooks
        .register("FieldServiceSettings", Arc::new(setup::SettingsHook))
        .register("Technician", Arc::new(setup::TechnicianHook))
        .register("TechnicianTimeOff", Arc::new(timeoff::TimeOffHook))
        .register("CustomerEquipment", Arc::new(setup::EquipmentHook))
        .register("ServiceRequest", Arc::new(request::RequestHook))
        .register("ServiceWorkOrder", Arc::new(work_order::WorkOrderHook))
        .register("ServiceAppointment", Arc::new(appointment::AppointmentHook))
        .register("ServiceContract", Arc::new(contract::ContractHook))
        .register("SalesInvoice", Arc::new(invoice::InvoiceLinkHook));
    hooks.add_site(PACKAGE, site);
    // The connector with Maps: only where Field Service Maps is installed.
    hooks.scoped(&[maps::PACKAGE.to_string()], |h| {
        h.register("ServiceWorkOrder", Arc::new(maps::Locate))
            .register("CustomerEquipment", Arc::new(maps::Locate))
            .register("Technician", Arc::new(maps::Sharing))
            .register("FieldServiceSettings", Arc::new(maps::Planning))
            .add_event_sink(Arc::new(maps::Sink));
    });
    // The connector with Forms: only where Field Service and Forms is installed.
    hooks.scoped(&[inspection::PACKAGE.to_string()], |h| {
        h.register("ServiceWorkOrder", Arc::new(inspection::Inspect)).add_event_sink(Arc::new(inspection::Readings));
    });
    // The connector with Sign: only where Field Service and Sign is installed.
    hooks.scoped(&[signoff::PACKAGE.to_string()], |h| {
        h.register("ServiceWorkOrder", Arc::new(signoff::SignOff)).add_event_sink(Arc::new(signoff::SignEvents));
    });
    // The connector with Finance: only where Field Service Memberships is installed.
    hooks.scoped(&[memberships::PACKAGE.to_string()], |h| {
        h.register("ServiceContract", Arc::new(memberships::Membership));
    });
    // The connector with Payments: only where Field Service Payments is installed.
    hooks.scoped(&[payments::PACKAGE.to_string()], |h| {
        h.register("ServiceWorkOrder", Arc::new(payments::OnSite)).add_event_sink(Arc::new(payments::PaymentEvents));
    });
}

/// The manifest of the connector app with Maps (`connectors/maps/app.yaml`): its package is `field_service_maps`, its
/// code this crate's. It ships with Field Service.
pub const CONNECTOR_MANIFEST: &str = include_str!("../connectors/maps/app.yaml");

/// The manifest of the connector app with Forms (`connectors/forms/app.yaml`): its package is `field_service_forms`.
pub const FORMS_CONNECTOR_MANIFEST: &str = include_str!("../connectors/forms/app.yaml");

/// The manifest of the connector app with Sign (`connectors/sign/app.yaml`): its package is `field_service_sign`.
pub const SIGN_CONNECTOR_MANIFEST: &str = include_str!("../connectors/sign/app.yaml");

/// The manifest of the connector app with Finance (`connectors/memberships/app.yaml`): its package is
/// `field_service_memberships`.
pub const MEMBERSHIPS_MANIFEST: &str = include_str!("../connectors/memberships/app.yaml");

/// The manifest of the connector app with Payments (`connectors/payments/app.yaml`): its package is `field_service_payments`.
pub const PAYMENTS_CONNECTOR_MANIFEST: &str = include_str!("../connectors/payments/app.yaml");

/// This app's reports.
pub fn reports() -> Vec<Arc<dyn ReportSource>> {
    vec![Arc::new(reports::FieldServiceReports)]
}

/// One workspace's upkeep, which the platform runs about once a minute where Field Service is installed, on whichever
/// replica is free, and may run again: makes the notices the workspace starts with (once), creates the work orders of due contract visits (once per visit), expires ended
/// contracts, reminds customers of their coming visits (once per visit) and refreshes the SLA verdicts of open work orders.
pub async fn maintenance(k: &Kernel, tenant: Uuid) -> Result<()> {
    let res = async {
        let schema = k.registry.schema(tenant).await?;
        let ctx = Ctx::system(tenant, schema);
        setup::ensure_defaults(k, &ctx).await?;
        let generated = contract::generate_due(k, &ctx).await?;
        let expired = contract::expire(k, &ctx).await?;
        let reminded = appointment::remind_due(k, &ctx).await?;
        let refreshed = work_order::refresh_slas(k, &ctx).await?;
        if generated + expired + reminded + refreshed > 0 {
            tracing::info!(%tenant, generated, expired, reminded, refreshed, "field service maintenance");
        }
        Ok::<_, Error>(())
    }
    .await;
    if let Err(e) = &res {
        tracing::warn!(%tenant, "field service maintenance failed: {e}");
    }
    res
}

pub(crate) const PACKAGE: &str = "field_service";

/// Whether the tenant behind `ctx` installed this package (hooks on shared entities check it).
pub(crate) fn installed(ctx: &Ctx) -> bool {
    ctx.schema.packages.iter().any(|p| p == PACKAGE)
}

/// Dispatchers and service managers plan and dispatch; technicians work what they are given.
pub(crate) fn is_dispatcher(ctx: &Ctx) -> bool {
    ctx.is_system || ctx.is_admin || ctx.has_role("Dispatcher") || ctx.has_role("Service Manager")
}

pub(crate) fn require_dispatcher(ctx: &Ctx, what: &str) -> Result<()> {
    if is_dispatcher(ctx) { Ok(()) } else { Err(Error::Forbidden(format!("only dispatchers and service managers can {what}"))) }
}

/// A whole-number field (missing or empty reads as 0).
pub(crate) fn int(doc: &Doc, key: &str) -> i64 {
    doc.get(key).and_then(Value::as_i64).unwrap_or(0)
}

pub(crate) fn ts(doc: &Doc, key: &str) -> Option<DateTime<Utc>> {
    s(doc, key).and_then(|v| ferrum_kernel::value::parse_datetime(v).ok())
}

/// When a step held on a phone without a connection was taken (`at`), sent later: within the step
/// before it (`floor`) and now, so a phone's clock cannot put it ahead; one more than five minutes
/// ahead is refused. None for a step taken now.
pub(crate) fn held_at(params: &Value, floor: Option<DateTime<Utc>>) -> Result<Option<DateTime<Utc>>> {
    let Some(at) = params.get("at").filter(|v| !v.is_null()) else { return Ok(None) };
    let at = at.as_str().and_then(|v| ferrum_kernel::value::parse_datetime(v).ok()).ok_or_else(|| Error::field("at", "must be a date and time"))?;
    let now = Utc::now();
    if at > now + Duration::minutes(5) {
        return Err(Error::field("at", "is later than now"));
    }
    Ok(Some(floor.map_or(at, |f| at.max(f)).min(now)))
}

/// A date-time in the kernel's canonical form (RFC 3339 UTC, milliseconds).
pub(crate) fn ts_value(t: DateTime<Utc>) -> Value {
    json!(t.to_rfc3339_opts(SecondsFormat::Millis, true))
}

pub(crate) fn opt_ts(t: Option<DateTime<Utc>>) -> Value {
    t.map_or(Value::Null, ts_value)
}

/// Quoted physical table of a child table field (`e_parent__field`, shortened when long).
pub(crate) fn child_table(ctx: &Ctx, entity: &str, field: &str) -> Result<String> {
    ctx.schema
        .entity(entity)
        .and_then(|e| e.children.get(field))
        .map(|c| ferrum_kernel::ddl::q(&c.table))
        .ok_or_else(|| Error::internal(format!("{entity}.{field} is not a table")))
}

/// A linked record, or `None` when it does not exist (link validation reports that to the user).
pub(crate) async fn linked(k: &Kernel, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid) -> Result<Option<Doc>> {
    match get(k, ctx, tx, entity, id).await {
        Ok(d) => Ok(Some(d)),
        Err(Error::NotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The stored version of the document being saved (`None` while it is being created).
pub(crate) async fn stored(hc: &mut HookCtx<'_>, doc: &Doc) -> Result<Option<Doc>> {
    match ferrum_domain::util::id(doc, "id") {
        Some(i) => store::load(hc.tx, &hc.ctx.schema, hc.entity, hc.ctx.tenant, i, false).await,
        None => Ok(None),
    }
}

/// The technician record of the signed-in user, if any.
pub(crate) async fn my_technician(k: &Kernel, ctx: &Ctx, tx: &mut Tx) -> Result<Option<Doc>> {
    if ctx.email.is_empty() || ctx.is_system {
        return Ok(None);
    }
    let found = k.find_tx(&sys(ctx), tx, "Technician", &[Filter::eq("user_email", ctx.email.to_lowercase())], None, 1).await?;
    Ok(found.into_iter().next())
}

include!(concat!(env!("OUT_DIR"), "/packages.rs"));
include!(concat!(env!("OUT_DIR"), "/ui.rs"));

/// This app's manifest (`app.yaml`).
pub const MANIFEST: &str = include_str!("../app.yaml");

/// This app's metadata packages, embedded at build time.
pub fn packages() -> std::result::Result<Vec<ferrum_meta::Package>, ferrum_meta::MetaError> {
    ferrum_meta::catalog::load_embedded(EMBEDDED)
}

#[cfg(test)]
mod tests {
    #[test]
    fn packages_validate_with_the_platform() {
        let mut all = ferrum_domain::packages().expect("platform packages");
        all.extend(ferrum_app_erp::packages().expect("ERP's packages"));
        let ours = super::packages().expect("app packages parse");
        assert_eq!(
            ours.iter().map(|p| p.name()).collect::<Vec<_>>(),
            ["field_service", "field_service_forms", "field_service_maps", "field_service_memberships", "field_service_payments", "field_service_sign"]
        );
        assert_eq!(ours[0].sql.len(), 3, "the exclusion constraints and the time-off index ship with the package");
        // The connectors are checked in the suites that install their other apps beside them (each depends on one).
        all.extend(ours.into_iter().filter(|p| p.name() == super::PACKAGE));
        ferrum_meta::Catalog::from_packages(all).expect("the app's metadata validates with the platform's");
        assert!(super::MANIFEST.contains("id: field-service") && super::MANIFEST.contains("packages: [field_service]"));
        ferrum_apps::AppManifest::parse(super::CONNECTOR_MANIFEST).expect("connectors/maps/app.yaml");
        assert!(super::CONNECTOR_MANIFEST.contains("packages: [field_service_maps]"));
        ferrum_apps::AppManifest::parse(super::FORMS_CONNECTOR_MANIFEST).expect("connectors/forms/app.yaml");
        assert!(super::FORMS_CONNECTOR_MANIFEST.contains("packages: [field_service_forms]"));
        ferrum_apps::AppManifest::parse(super::SIGN_CONNECTOR_MANIFEST).expect("connectors/sign/app.yaml");
        assert!(super::SIGN_CONNECTOR_MANIFEST.contains("packages: [field_service_sign]"));
        ferrum_apps::AppManifest::parse(super::MEMBERSHIPS_MANIFEST).expect("connectors/memberships/app.yaml");
        assert!(super::MEMBERSHIPS_MANIFEST.contains("packages: [field_service_memberships]"));
        ferrum_apps::AppManifest::parse(super::PAYMENTS_CONNECTOR_MANIFEST).expect("connectors/payments/app.yaml");
        assert!(super::PAYMENTS_CONNECTOR_MANIFEST.contains("packages: [field_service_payments]"));
    }

    #[test]
    fn the_interface_is_a_release_the_platform_takes() {
        let m = ferrum_apps::AppManifest::parse(super::MANIFEST).expect("app.yaml");
        assert_eq!(m.routes(), vec![("field-service".to_string(), vec![])]);
        let files = super::UI.iter().map(|(p, b)| (p.to_string(), b.to_vec())).collect();
        let ui = ferrum_apps::ui::prepare("field-service", files).expect("ui/dist is an interface release");
        assert!(super::UI.iter().any(|(p, _)| *p == "index.html") && !super::UI.iter().any(|(p, _)| p.starts_with('.')), "{}", ui.digest);
    }
}
