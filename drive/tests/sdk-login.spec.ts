import { expect, test } from "@playwright/test";
import { fromLogin } from "../../crates/fsync-web/browser/login";

test("renewal never replays expired or rejected login grants", () => {
  const start = Date.now();
  const grant = {token: "example", lifetime: 900_000};
  const source = fromLogin(grant, start);
  expect(source(false)).toBe("example");
  expect(source(true)).toBeNull();
  expect(source(false)).toBeNull();
  expect(fromLogin(grant, start - grant.lifetime)(false)).toBeNull();
  expect(fromLogin(grant, start - grant.lifetime + 4_000)(false)).toBeNull();
  expect(fromLogin(null, start)(false)).toBeNull();
  expect(fromLogin({...grant, lifetime: NaN}, start)(false)).toBeNull();
  expect(fromLogin({...grant, token: ""}, start)(false)).toBeNull();
});
