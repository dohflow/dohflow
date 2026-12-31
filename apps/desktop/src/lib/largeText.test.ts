import { act, renderHook } from "@testing-library/react";

import { useLargeText } from "./largeText";

afterEach(() => {
  document.documentElement.style.fontSize = "";
});

describe("useLargeText (personal-cfo-i93n3.25)", () => {
  it.each([
    ["27px", false],
    ["28px", true],
  ])("at a root size of %s is %s", (size, large) => {
    document.documentElement.style.fontSize = size;
    expect(renderHook(() => useLargeText()).result.current).toBe(large);
  });

  it("is read again when the window resizes", () => {
    const { result } = renderHook(() => useLargeText());
    expect(result.current).toBe(false);
    document.documentElement.style.fontSize = "28px";
    act(() => {
      window.dispatchEvent(new Event("resize"));
    });
    expect(result.current).toBe(true);
  });
});
