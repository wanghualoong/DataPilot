import { describe, expect, it } from "vitest";
import { mainAccount } from "./models";

const providers = [{ id: "a", name: "DKU", baseURL: "https://gw.example/v1" }, { id: "b", name: "NetID", baseURL: "https://gw.example/v1/" },
                   { id: "c", name: "Other", baseURL: "https://other.example/v1" }];
const accounts = { b: { username: "u1", displayName: "Tim" } };

describe("mainAccount", () => {
  it("uses the main provider's own account", () => {
    expect(mainAccount({ providers, accounts, roles: { main: { providerId: "b" } } })?.name).toBe("Tim");
  });
  it("falls back to another provider on the same gateway", () => {
    const a = mainAccount({ providers, accounts, roles: { main: { providerId: "a" } } });
    expect(a?.name).toBe("Tim");
    expect(a?.providerId).toBe("b");
  });
  it("shows nothing for an unrelated gateway", () => {
    expect(mainAccount({ providers, accounts, roles: { main: { providerId: "c" } } })).toBeUndefined();
  });
});
