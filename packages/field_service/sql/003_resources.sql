-- Resources (vehicles, tools): as for technicians, the active rows of appointments (busy) of one resource never
-- overlap, whatever writes them. Back-to-back slots are fine.
alter table e_service_appointment__resources
  add constraint fs_resource_no_overlap
  exclude using gist (tenant_id with =, resource with =, tstzrange(slot_start, slot_end, '[)') with &&) where (busy);

-- A busy row always carries a real time range.
alter table e_service_appointment__resources
  add constraint fs_resource_slot_valid
  check (not busy or (resource is not null and slot_start is not null and slot_end is not null and slot_end > slot_start));
