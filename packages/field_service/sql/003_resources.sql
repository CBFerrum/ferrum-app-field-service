-- Resources (vehicles, tools): as for technicians, the active rows of appointments (busy) of one resource never
-- overlap, whatever writes them. Back-to-back slots are fine. Each statement may run again.
alter table e_service_appointment__resources drop constraint if exists fs_resource_no_overlap;
alter table e_service_appointment__resources
  add constraint fs_resource_no_overlap
  exclude using gist (
  -- window: safe, PostgreSQL cannot add an exclusion constraint `not valid`, so it is added whole. The table is new with this
  -- release (the first with resources on a visit): the schema sync makes it and runs this file in one start, before any
  -- request, so it is empty and nothing waits. Were rows there all the same, the add checks every one.
  tenant_id with =, resource with =, tstzrange(slot_start, slot_end, '[)') with &&) where (busy);

-- A busy row always carries a real time range.
alter table e_service_appointment__resources drop constraint if exists fs_resource_slot_valid;
alter table e_service_appointment__resources
  add constraint fs_resource_slot_valid
  check (
  -- window: safe, the table is new with this release and empty when this runs (see above).
  not busy or (resource is not null and slot_start is not null and slot_end is not null and slot_end > slot_start));
