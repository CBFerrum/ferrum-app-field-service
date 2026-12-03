# Changelog

## 0.9.0

Field Service 0.9.0 (package `field_service` 0.3.0) with four new connector apps shipped in this repository, each offered where Field Service and its other app are both installed, and each with a suite proving a workspace without it works as before: `field-service-forms` (`requires: {field-service: ">=0.9", forms: ">=0.9"}`), `field-service-sign` (`requires: {field-service: ">=0.9", sign: ">=0.6"}`), `field-service-memberships` (`requires: {field-service: ">=0.9", finance: ">=0.14"}`) and `field-service-payments` (`requires: {field-service: ">=0.9", payments: ">=0.3"}`). Service Contract's agent block says its submit and cancel reach Finance (`external: [submit, cancel]`). The server lists the four manifests (`FORMS_CONNECTOR_MANIFEST`, `SIGN_CONNECTOR_MANIFEST`, `MEMBERSHIPS_MANIFEST`, `PAYMENTS_CONNECTOR_MANIFEST`) beside Maps'. Every new action asks for write: no read-action registry row.

**Customers told by template, by e-mail and by text (S2-FS1).** Every message to a customer is one of seven templates of the package (`field_service.visit_scheduled`, `visit_reminder`, `on_the_way`, `work_done`, `request_received`, `request_tracking`, `request_rejected`), sent through the platform's messages: the workspace edits the wording and adds languages in Settings, Message templates. Each goes by e-mail and, where a number was given for the job (the work order's or its request's, never the customer master's) and the workspace has a text channel, by text. New: a reminder before the visit (`reminder_hours` in the settings, 24 by default, 0 for none; once per visit, again after a move) and a note when the work is done. Nothing of the Mail app is written any more (no `Communication`). Tests `messages_it` (7).

**An erasure clears coordinates too (platform N7).** A personal-data erasure now also empties a request's, a work order's and a piece of equipment's `latitude` and `longitude`, and a technician's home position (`portal_it::a_customers_contact_and_site_location_are_erased_on_request`).

**Inspections through Forms (S11-C7a).** A new connector app, `field-service-forms` 0.1.0 (package `field_service_forms` 0.1.0, `FORMS_CONNECTOR_MANIFEST`, `requires: {field-service: ">=0.9", forms: ">=0.9"}`): a checklist template names a published form of Forms, a work order with that template carries it, and its technician opens it on the job by one link (`open_inspection`; Forms' `send_survey` with delivery Link, key `inspection:{work_order}:{form}`). When it is answered, the answers come back onto the work order as `fsf_readings` (once per event, the latest revision only), and the settings may require it before completion. The job sheet has an Inspection section. Tests `forms_it` (9).

**The customer signs in person through Sign (S11-C7b).** A work report document (`field_service.work_report`: the job, checklist, parts, work and hours, no price or cost) any member who reads the work order may make. A new connector app, `field-service-sign` 0.1.0 (package `field_service_sign` 0.1.0, `SIGN_CONNECTOR_MANIFEST`, `requires: {field-service: ">=0.9", sign: ">=0.6"}`): on site the technician starts a sign-off (`sign_off`: the work report as a PDF, one Sign request per attempt with one In Person signer, made as the technician who hosts it), opens the signing page once Sign has sent it (`sign_off_link`, 15 minutes, saying they checked who signs) or withdraws it (`withdraw_sign_off`). Signed, the sealed PDF is copied onto the work order and stands for the drawn signature at completion. Tests `sign_it` (8).

**Memberships through Finance (S3-13).** A new connector app, `field-service-memberships` 0.1.0 (package `field_service_memberships` 0.1.0, `MEMBERSHIPS_MANIFEST`, `requires: {field-service: ">=0.9", finance: ">=0.14"}`): a service contract with a subscription plan starts its subscription of Finance when it is submitted (once, key `contract:{contract}`; a refusal of Finance refuses the submit), and cancelling the contract cancels it at the period's end. Its member discount comes off billable parts, tasks, labour and call-outs of the contract's work orders while the subscription is Trialling, Active or Past Due; what warranty or cover makes free stays free, and expenses are untouched. Tests `memberships_it` (7).

**Payment on site through Payments (N3).** A new connector app, `field-service-payments` 0.1.0 (package `field_service_payments` 0.1.0, `PAYMENTS_CONNECTOR_MANIFEST`, `requires: {field-service: ">=0.9", payments: ">=0.3"}`): on an invoiced work order the technician takes payment by a pay link (`take_payment`: one payment of what the invoice owes on the settings' on-site account, key `on-site:{work_order}:{attempt}`; an open one is answered again, a new one made only after the last ended; the link sent by the template `field_service_payments.pay_link` when asked) or records cash on a manual account (`record_cash`, under Payments' grant "Record Money Received", keys `cash:` and `cash-received:`). Each of Payments' events is claimed once and the payment read: Paid only when Payments says Captured. No QR code, no card reader. The job sheet and the office view have a Payment section. Tests `payments_it` (9).

## 0.8.0

Needs Field Service 0.7.0's platform. A **connector app with Maps**, `field-service-maps` 0.1.0 (package `field_service_maps` 0.1.0), shipped in this repository (`connectors/maps/app.yaml`, `CONNECTOR_MANIFEST`) and offered where Field Service and Maps (>= 0.1) are both installed. Without it, nothing here changes: the board, the technician suggestions and the customer's tracking page are as they were (a test proves it), and the board has no `positions` key, which is how the screens know to hide the map. Field Service itself gains no database change and no new dependency on Maps (Maps is a development dependency for the tests only; every call is `Kernel::call_tx` on a `uses` of the connector's package).

**Job sites found on the map.** A work order or a piece of equipment saved with an address and no coordinates is looked up once (`maps.map_request.create`, key `geocode:{record}:{address digest}`; the answer lands later from `maps.request.done`). An older answer never overwrites a newer address, coordinates a person typed or dragged are never overwritten (`fsm_located` empty), and a save never fails because Maps said no. `fsm_geocode` in the settings switches it off.

**Plan the day.** A dispatcher asks for a plan of the day's waiting work orders over the technicians who work it (`plan_day`: each technician's hours that day in their time zone, home as start and end, skills and territory, the break in the settings; visits already booked are fixed jobs bound to their technician). Maps solves it; `plan_result` shows who goes where and what could not be placed, and `apply_plan` schedules each visit on its own, one key per plan: a work order changed since the plan, or one that no longer fits (time off, a clash), is listed, never forced.

**Share my position, and the customer follows.** A technician switches their own phone's sharing on after reading Maps' consent text (`share_location`; only their own, again checked by Maps). Setting off for a visit while sharing opens a link for the customer, in the "on the way" email; Maps' arrival estimate lands on the visit and on the tracking page; arriving, cancelling or completing ends it. The dispatcher's board lists where sharing technicians are (`positions`: where and when, nothing else), and nobody else's.

**Screens.** The board has a Map and a Plan the day beside the lanes (only where it has `positions`), the technician's day a sharing switch that shows the consent text first, and a phone keeps its positions while it has no connection (a day old is dropped; Maps saying off stops the watching). Arabic and Hindi complete.

Registry rows the platform pin needs (`docs/registry/read-actions.md`, actions declared `permission: read` that are not read-only): `share_location` on Technician (A: the presser's own part; test `only_the_technician_switches_their_sharing`), `plan_day` and `apply_plan` on Field Service Settings (D: the handler asks for a dispatcher, and what it changes it changes as the presser; test `only_a_dispatcher_plans_and_applies`). A Dispatcher may read but not write the settings, so these cannot ask for write.

## 0.7.0

Needs a platform with portal roles that every customer holds (Ferrum main after #336, `portal_default`). Package `field_service` 0.2.1. Three new SQL files (`002_time_off.sql`, `003_resources.sql`; each table is new with this release) and new entities: `TechnicianTimeOff`, `ServiceResource`, `ServiceTask` and their child tables; nothing existing is changed or removed, and an older workspace opens as it was.

**Service levels in working hours, with holds and an early warning.** A workspace, or a contract, may name a working calendar, and the response and resolution times count only its open hours. A dispatcher puts a job on hold (waiting for the customer, for parts, other) and resumes it, and the clock stops in between; arriving on site ends a hold. The job's creator is told when it turns At Risk by an automation the workspace can reword or switch off. A job on hold shows the neutral status Paused.

**A technician's time off and blocked time.** Leave, sickness, training, vehicle service or other: a visit is never booked into it and a block is never put over a booked visit, whichever comes second, under one lock with the visit booking. The ranking calls the technician unavailable and says why; the dispatch board's data carries the blocks, drawn on the lane with their reason as text.

**Follow-up work orders.** The crew, or a dispatcher, raises a follow-up from a job that is on site, completed or invoiced (`create_follow_up`, once per key): it carries the customer, contact, equipment, site and required skills, names the job it follows and waits as New for a dispatcher.

**Vehicles and tools booked with a visit.** A workspace keeps its resources; a visit names the ones it needs and a resource is never on two active visits at the same minute: the database refuses it, as it does for technicians. The planning panel chooses them and the visit's block names them.

**A price book of flat-rate tasks, and a call-out charge** (money). A job lists the tasks done, each at the price the book had when it was added (never re-priced), and each becomes one invoice line; a call-out charge from the settings is invoiced once per visit that reached the site. A task added on the phone without a connection is added once (its ref), shown at the price book as last fetched with the time it was fetched, and the server's price replaces it when it is sent. Minimum charges and after-hours rates need ERP to price a set of lines and are not approximated here.

**The customer's portal role** `Service Customer` (held by every customer without being given): a customer's people see and file their own service requests, and see the work orders and visits for their address, and none of the costs, internal notes, crew, checklist, parts or service-level figures. The public request form and the tracking link answer a signed-in customer exactly as anyone: the form and the link are the right, not the session.

**Stock and invoices through ERP's operations.** Parts leave stock through ERP's `issue_stock` and the invoice is ERP's `draft_invoice` (lines it cannot price here are priced by `price_document`), each called through the platform's gate in the work order's own transaction, under a key made of the work order (and the part, or the invoicing), so each happens once. The app no longer compiles against ERP; where ERP lacks an operation the feature says which one is missing and does nothing. Needs an ERP that offers the two operations (the app's `requires` is raised when ERP releases them). A work order keeps ERP's stock entry on each part and counts its invoicings, so one whose invoice was deleted or cancelled can be invoiced again.

**Erasure reaches more.** A customer's site address (on requests, work orders and the installed base), a request's source address and the name on a signed-off job are declared for a personal-data request. Coordinates are decimals, which the platform cannot erase yet: they stay until it can.

## 0.6.4

Needs the same platform as 0.6.3. Package `field_service` 0.2.0. No database or interface change.

**Every action says what it promises.** All twelve actions carry a contract (effect, what they return, what done means) and declare the parameters their handlers read: `suggest_technicians` (`start`, `end`, `duration_minutes`; a query, run read-only) and `schedule` (`start`, `end`, `duration_minutes`, `technician`, `technicians`, `notes`) are in the capability catalog, so an agent plans a job through the same operation as the dispatch board; `start_travel`, `arrive` and `complete` declare `at`. `dispatch`, `start_travel`, `reject` and `tracking_link` queue a customer mail and are outside effects. Through the gate `schedule` takes `technicians` as ids separated by commas (an action parameter has no list type); the board still sends a list. The record page may now ask "When It Was Done" before Start Travel, Arrive and Complete; Field Service's own pages are unchanged. Tests: `tests/contracts_it.rs`.

## 0.6.3

Needs a platform with `reports::readable_choice` and `readable_default` (Ferrum main after #314). No database or interface change.

**Reports show only what the caller reads** (Ferrum's K0-7). Each grouping names the work order's field it reads (Priority, Work Type and Territory are `planning` fields): a grouping the caller cannot read is refused, and without a choice the report's default falls back to the first grouping they read (`fs_sla_compliance` defaults to Priority, then Status). The parts report's company filter is refused to whoever cannot read work orders' company. Columns: the parts report leaves out Cost, and the contract report leaves out Labour and Parts Cost and Margin, for those without the `costing` group; the contract report's Invoiced Work and Revenue (summed from sales invoices) only show to those who read every sales invoice. Tests: `a_report_refuses_grouping_by_a_field_the_caller_cannot_read`, `a_report_s_default_falls_back_to_a_readable_grouping`, `a_report_leaves_out_columns_the_caller_cannot_read` (`tests/access_it.rs`).

## 0.6.2

Needs a platform with `reach_links` (Ferrum main after #314). No database or interface change.

**The links that decide whose records a customer reaches are declared** (Ferrum's K0-2, docs/guides/05). The public request form names a customer by the email address given and links only that customer's unit (`src/site.rs`), and a request is that customer's; so `CustomerEquipment.customer` and `ServiceRequest.customer` are in their entities' `reach_links`, and a merge that moves them is an administrator's (`scripts/reach_links.py` lists none left). Test: `a_customer_on_the_public_side_reaches_only_their_own_equipment` (`tests/access_it.rs`).

## 0.6.1

Needs the same platform as 0.6.0. No database or interface change.

**Pressing an action that changes a record needs the right to change it** (Ferrum's K0-6 rule, docs/guides/05). `ServiceRequest.make_work_order` and `ServiceWorkOrder.create_invoice` were declared `permission: read`, so anyone who could read a request and create work orders could convert it, and anyone who could read a work order and create sales invoices could invoice it (and mark it Invoiced). Both are `permission: write` now; dispatchers and service managers keep them. Test: `a_reader_cannot_convert_a_request_or_invoice_a_work_order` (`tests/access_it.rs`). The integration suites added from now on run on the platform's test kit (`ferrum-testkit`, a dev-dependency), each test in its own workspace.

## 0.6.0

Needs Ferrum 0.4.0 (apps' upkeep runs one workspace at a time, on whichever replica is free). No database or interface change.

**Upkeep is one workspace's.** `maintenance(k, tenant)` makes the work orders of due contract visits, expires ended contracts and refreshes the SLA verdicts of open work orders in the one workspace the platform hands it; the list of workspaces and the installation check are the platform's.

## 0.5.5

Needs the same platform as 0.5.4. No database change. Interface only, `ui/dist` rebuilt with Ferrum-Frontend `c968269`.

- Three backups a `sed -i` left in `ui/src` (`work.css-E`, `board.css-E`, `styles.css-E`) are gone. Nothing used them; the interface is rebuilt because its source digest counted them.

## 0.5.4

Needs the same platform as 0.5.3. No database change. Interface only, `ui/dist` rebuilt with Ferrum-Frontend `06bd1a2`.

- The offline day, jobs and steps are kept in the storage the client gives (`offlineEnv().storage`), not a copy of its
  own.
- The two routes to the screens apps no longer have (`apps/:app/settings`, `x/:app/:page`) are gone.
- The page starts through the frontend's `mountApp`; the
  interface lint has no baseline file any more.

## 0.5.3

Customers' tracking links are signed with a key Field Service derives from its own key in the workspace's vault, made when needed and kept nowhere. Until now the key was made on first use and kept unsealed in a table of its own (`field_service_secret`), so whoever could read the database (a report, a backup, a support session) could sign a link for any request whose id they knew, with any expiry, and follow its visit from then on. The table is gone. A link names the version of the key it was signed with (`{request}.{expiry}.v{version}.{signature}`), so a rotation of Field Service's key leaves the links already sent working until they expire; while the vault is closed the request form and the tracking page answer 503 rather than make or check a link. The app now takes its vault handle as it registers: register it as the server does, `hooks.app("field-service", …)`.

## 0.5.2

Rebuilt with Ferrum-Frontend 9e7190c, the design system as tuned after the landed build was reviewed. The left menu's icons are chosen so that none repeats on more than three rows and each fits its row; their drawings load beside the first page instead of inside it, so the page starts lighter; a row that scrolls sideways fades at the edge where there is more, in every browser and with reduced motion; a printed record leaves out empty fields and keeps its totals with the table; menus and popovers sit inside the page's landmarks for assistive technology; a selection bar folds what does not fit into More on a narrow screen. Nothing else changes.

## 0.5.1

The interface follows the upgraded design system, rebuilt with Ferrum-Frontend 76c4fad. Text uses the kit's type roles (nothing under 12px) and controls its height tokens; loading shows skeletons shaped like what is coming; empty, no matches, denied, offline and failed are told apart; status colours come from stored state ids. The interface check now runs the UI lint against an empty baseline. The job sheet shows the kit's saving status and never claims saved.

## 0.5.0

Work done without a connection is done once, and nothing the server refuses is lost (Ferrum's closure review, FEO-001 to FEO-003).

- Each step sent from the phone carries its key to the server, which keeps a receipt (Ferrum 121): an answer lost after the server did it, a reload or a second tab gives the same answer and does nothing twice. A change goes with a digest of what it does, since it is made again on the job as it stands. Setting off, arriving and completing online go with the same key and time they would carry if they waited.
- A part, labour or expense row added on the phone carries the ref it was added under (`client_ref`, a new hidden field of those rows): sent again, it is found and not added twice, and taking it out goes by that ref when the add may have reached the server.
- A photo or signature already on the job, by its content's digest, is not uploaded again.
- A step the server refuses is kept, with its picture, under Refused, waiting for you on My day: try it again, save a copy, or discard it (confirmed, and noted on the job). Until then its job is not completed, even after a reload; before, the next send after a reload completed it.
- One tab of the phone sends at a time (Web Locks).

Built with Ferrum-Frontend 833854a, whose client sends the operation's digest beside its key.

## 0.4.14

The reports it defines in code (their titles and parameters) have names in Arabic and Hindi too, with its models' and manifest's (374 each in ui/src/locales/names). Translated by the model, to be reviewed by native speakers.

## 0.4.13

Rebuilt with Ferrum-Frontend 43d7779: the names of its models, fields and manifest in Arabic and Hindi (373 each in ui/src/locales/names, which the platform serves to every page of the workspace, so a record's labels, the launcher and the bar read in the person's language), and the sentences its pages still showed in English (split around a link or a figure, built in code from a template or word by word) whole and translated (383 words each in ui/src/locales). Translated by the model, to be reviewed by native speakers.

## 0.4.12

Rebuilt with Ferrum-Frontend 046a3a2: the sentences its pages built in code (counts, dates, what a toast or a screen reader says) go through t() too, as whole sentences where code chose a word, and carry built-in Arabic and Hindi (335 words each in ui/src/locales, translated by the model and to be reviewed by native speakers).

## 0.4.11

The assistant knows what its records mean in its pages (contributes.shell.assistant): their states, what counts and where figures come from, with questions it suggests asking there.

## 0.4.10

Rebuilt with Ferrum-Frontend 389b2af: its own words carry built-in Arabic and Hindi (294 words each, ui/src/locales, translated by the model and to be reviewed by native speakers), fetched for the page's language only. The labels it keeps in objects, its dialogs, its page titles and the words it keeps in variables go through t() as well, and the names and sizes it shows as they are keep their order right to left. Its pages are drawn once their words are in, and its entry carries only the parts of the kit it uses.

## 0.4.9

Rebuilt with Ferrum-Frontend 1f5981d: an action's link, code or token shown once is kept in a dialog to copy, and on a page that reads right to left, English left untranslated keeps its own order. Its own words go through the kit's t() (270 places), so a workspace's own words for its language reach them, and Admin, Interface words lists them under it (dist/words.json).

## 0.4.8

Rebuilt with Ferrum-Frontend 8a1c2e7: a workspace's own words for its interface (Admin, Interface words) reach its pages as they load; an attachment field that holds a picture shows it; and a value another record already has is said so, where the form said the record had been changed by someone else. Its own screens' margins, paddings, borders, alignment and insets go by the line's start and end, so they mirror right to left as the kit's do; what it places by coordinates (boards, timelines, charts, handles) stays as it was.

## 0.4.7

Rebuilt with Ferrum-Frontend 9d80f4f: right to left, its pages mirror as they read (icons that point along the line, margins and alignment by the line's start and end, arrow keys along it), and the records pages' words are in Arabic and Hindi.

## 0.4.6

Rebuilt with Ferrum-Frontend 204b713: a new record's box whose default is 1 shows ticked, as it is saved.

## 0.4.5

Rebuilt with Ferrum-Frontend 6cfda39: an action's dialog says every refusal, the errors on what the action made (another record's rows) among them, and an action with parameters and a confirmation asks once.

## 0.4.4

Rebuilt with Ferrum-Frontend b39fffb: its pages show times on a person's own clock when they chose one on their Account page, while today and due dates stay on the workspace's day.

## 0.4.3

Rebuilt with Ferrum-Frontend d350579: its pages show times on the workspace's clock, naming the zone when it is not the browser's, a draft numbered on submit is headed as a draft, and a record of an app that is not installed says so.

## 0.4.2

Rebuilt with Ferrum-Frontend 20d08e5: a record page reads an empty number or check as the server does, so an action whose condition needs one shows, and a workspace's settings open as their one record.

## 0.4.1

The record pages ask for what their actions read: a service request's Reject needs the reason the customer is told and never asked for it, so it could not work from the request's page; Create Work Order can take a company, Customer Tracking Link can email the link, and it now says the link and how long it works; Cancel Work Order keeps a reason. Schedule and Suggest Technicians need a time, which the work order's page and the dispatch board ask for: a record page no longer offers them as buttons. The suite's reports cover the work order it moves thirty hours back (it failed between midnight and 06:00 in London).

## 0.4.0

A job can be finished without a connection (Ferrum docs/offline.md). The job as last opened is kept on the phone under the workspace's offline lease, with what the page needs to know about the person and what the settings ask before a job is completed, and opens offline from the day or by its link, under Field Service's own worker. What the technician does there waits on the phone as work not sent yet, kept whatever the lease says, and goes in the order taken when the connection is back: setting off and arriving; the checklist, parts, time, expenses and notes; photos and the customer's signature, whose pictures wait in IndexedDB; and completing the job. A change goes as what it does (a task ticked, a row added or taken out, a field set) and is made again on the job as it stands then, against its version, so nobody else's change is undone. One the server refuses is dropped and the reason said, and the job is then not completed after it, so it stays open to be put right; the other steps still go. Setting off, arriving and completing carry when they were taken (`at` on the actions, within the step before it and now), so arrival and completion times, and the SLA verdict on them, are when they happened rather than when the phone sent them; the customer is not emailed "on the way now" for setting off sent long after. The page says when the job was kept and how many steps wait. Built with Ferrum-Frontend 2c4c398.

## 0.3.1

Time added by hand is read on the workspace's clock, as the job shows it: a technician whose phone is set to another time zone no longer records hours shifted by the difference. Time that ends in the future is refused, by the page and by the server ("is still to come: record time once it is worked"), with five minutes' slack for a phone's clock a little ahead. Built with Ferrum-Frontend 2c4c398.

## 0.3.0

A technician's day works without a connection (Ferrum docs/offline.md). The day as last loaded is kept on the phone for the person signed in, under the workspace's offline lease, and shown when the server cannot be reached, saying when it was loaded; it is forgotten when the lease ends, when someone else signs in, or when they are signed out everywhere. Setting off and arriving, taken offline, wait on the phone as work not sent yet and go in the order taken when the connection is back; one the server refuses (the job moved meanwhile) is dropped and the reason said. The day's page opens offline under Field Service's own worker, and the app may be installed on a phone. Finishing a job (its checklist, parts, signature and proof) still needs the connection.

## 0.2.4

Rebuilt with Ferrum-Frontend ae13c69: in a workflow state that names what may change, the other fields show read-only, and the fields the state needs show required.

## 0.2.3

Personal-data requests find service request, service work order, technician records by the person's phone number as well as their email, and list the technician records holding their name apart, for an administrator to judge (never erased for the name alone) (Ferrum's FERRUM-PRIVACY-002).

## 0.2.2

Rebuilt with Ferrum-Frontend daeadda: after an action runs, a record page shows what the action said it did rather than only that it is done.

## 0.2.1

Rebuilt with Ferrum-Frontend 89b7cc7: a field's label names its control for assistive technology, and a record whose title is a link shows that record's title, not its id.

## 0.2.0

- Field Service has an interface of its own, at /field-service/. It opens on the dispatch board for
  dispatchers and service managers, and on My day for technicians.
- The dispatch board shows a day across the technicians' lanes, shaded outside each one's working
  hours in their own time zone, with the drive between jobs drawn and flagged when it does not fit.
  Waiting jobs sit beside the lanes with how long their service level has left. Drag a job onto a
  lane to schedule it; while you hold it, the server ranks the technicians for that time and the
  board says why. Drag a visit to move it, pull its edge to change its length, hold Alt to add a
  technician instead of moving it. A move shows at once and, if the server refuses it, goes back with
  the reason on the lane. The keyboard and the job's drawer do everything the pointer does, and one
  button dispatches every visit that is planned but not sent. A week view shows how full each
  technician's days are.
- My day is built for a phone: the jobs in order, each with its address, directions, a number to
  call, the drive to it and its service level, and the one next step on the job in hand. When the
  dispatcher moves a job, it says so. A job's page has large ticks for the checklist, parts with
  their serial numbers, a timer for time, expenses, photos made smaller before they are sent, the
  customer's signature, and a bar that offers only the next step: start travel, arrive, complete.
- A work order has a page for the office: where it is on its way, its service-level clocks, the
  customer, site and equipment with warranty and contract cover, its visits and what happened, what
  it cost against what it bills, the invoice with covered lines marked, earlier jobs on the same
  equipment, and a tracking link to copy.
- Personal data: a person's request now reaches technicians.

## 0.1.1

- Requires the ERP app (Ferrum docs/plan/apps-ui.md §13): installing it in a workspace without ERP
  installs ERP whole, with its interface, rather than a few of its packages.
- Declares where it keeps people's personal data, so Administration → Personal data exports and
  erases it for a person (by email).

## 0.1.0

- First release: field service on Ferrum's own customers, items, stock and books. Service requests
  from staff, the helpdesk and a rate-limited public endpoint become work orders whose status
  follows their appointments (New → Scheduled → Dispatched → En Route → On Site → Completed →
  Invoiced, or Cancelled); SLA deadlines come from the service contract or the priority and are
  re-judged by maintenance. Appointments reserve one or more technicians' time, with double
  booking made impossible by an exclusion constraint; an explainable ranking (skills, territory,
  working hours in the technician's time zone, haversine travel from home or the previous job,
  workload) and a dispatch board help plan. Completion checks required checklist items, the
  customer's signature and stock, issues the parts from the technician's van on a Material Issue
  and freezes the job, which is then invoiced exactly once as a draft Sales Invoice (parts at
  price-list rates, labour hours × bill rate, billable expenses, warranty and contract coverage at
  zero), automatically if configured. Service contracts carry SLAs, coverage and maintenance plans
  whose visits are created exactly once; customers follow requests with signed, expiring tracking
  links; six reports cover status, first-time fix, SLA compliance, utilization, parts and revenue
  per contract.
