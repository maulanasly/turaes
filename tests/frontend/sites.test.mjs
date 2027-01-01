import test from "node:test";
import assert from "node:assert/strict";
import { certStatus } from "../../static/js/lib/sites.js";

test("a certificate that should have been renewed stands out", () => {
  const now = Date.parse("2027-01-01T00:00:00Z");
  const at = (cert_expires_at) => certStatus({ https: true, cert_expires_at }, now);
  assert.deepEqual(at("2027-03-31 00:00:00"), { text: "89 days left", late: false });
  assert.deepEqual(at("2027-01-15 00:00:00"), { text: "14 days left", late: false });
  assert.deepEqual(at("2027-01-14 23:00:00"), { text: "13 days left", late: true });
  assert.deepEqual(at("2027-01-02 01:00:00"), { text: "1 day left", late: true });
  assert.deepEqual(at("2026-12-31 00:00:00"), { text: "Expired", late: true });
  assert.equal(at(null).text, "Date unknown");
  assert.equal(certStatus({ https: false }, now).text, "No HTTPS");
});
