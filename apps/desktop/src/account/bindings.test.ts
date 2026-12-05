import { commands } from "../bindings";

// The DohFlow account's command surface (personal-cfo-2bxkg.6 slice d1). It lives here, in the named
// account directory, because nothing outside it may name these commands (ADR 0066-A decision 4).
// src/bindings.test.ts pins every other command.
describe("generated account IPC bindings", () => {
  it("exposes exactly the seven account commands", () => {
    expect(
      Object.keys(commands)
        .filter((name) => name.startsWith("dohflowAccount"))
        .sort(),
    ).toEqual([
      "dohflowAccountDevices",
      "dohflowAccountSession",
      "dohflowAccountSignInBegin",
      "dohflowAccountSignInPoll",
      "dohflowAccountSignInStop",
      "dohflowAccountSignOut",
      "dohflowAccountStatus",
    ]);
  });
});
