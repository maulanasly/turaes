// Org roles, weakest first. Mirrors `Role` in src/authz.rs; the server stays
// the authority, this only decides which controls are worth showing.
const ROLES = ["viewer", "developer", "admin", "owner"];

// An unresolved role (the /me lookup failed) hides nothing: the API still
// rejects what the user may not do, and hiding would lock out real admins.
export function roleAtLeast(role, floor) {
  if (!role) return true;
  return ROLES.indexOf(role) >= ROLES.indexOf(floor);
}

// Minimum role per app tab; tabs not listed are open to viewers.
const TAB_FLOOR = { environment: "developer", logs: "developer", settings: "developer" };

export function canSeeTab(role, tab) {
  return roleAtLeast(role, TAB_FLOOR[tab] || "viewer");
}
