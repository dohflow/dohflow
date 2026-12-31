import { middleTruncate } from "./middleTruncate";

/// A line that holds `width` UTF-16 units: the measurement is injected, so no layout is involved.
const line = (width: number) => (text: string) => text.length <= width;

const LONG = "Retirement planning with a smaller monthly contribution — Conservative";

describe("middleTruncate (personal-cfo-i93n3.25)", () => {
  it("keeps the beginning and the ending in whole words, without the leading dash", () => {
    expect(middleTruncate(LONG, line(14))).toEqual({ start: "Retirement…", end: "Conservative" });
    expect(middleTruncate(LONG.replace("Conservative", "Aggressive"), line(14))).toEqual({
      start: "Retirement…",
      end: "Aggressive",
    });
  });

  it("takes as many whole words as each line holds", () => {
    expect(middleTruncate(LONG, line(27))).toEqual({
      start: "Retirement planning with a…",
      end: "contribution — Conservative",
    });
  });

  it("splits a single long word into its beginning and ending", () => {
    const token = `${"a".repeat(50)}${"z".repeat(50)}`;
    expect(middleTruncate(token, line(10))).toEqual({
      start: `${"a".repeat(9)}…`,
      end: "z".repeat(10),
    });
  });

  it("never cuts an emoji or a combining mark in half", () => {
    const family = "👨‍👩‍👧"; // one grapheme, 8 UTF-16 units
    const accented = "e\u0301"; // one grapheme, 2 units
    const result = middleTruncate(`${family.repeat(6)}${accented.repeat(20)}`, line(11));
    expect(result).toEqual({ start: `${family}…`, end: accented.repeat(5) });
  });

  it("works on right-to-left names in logical order", () => {
    expect(middleTruncate("תוכנית חיסכון לפרישה עם תרומה חודשית קטנה", line(8))).toEqual({
      start: "תוכנית…",
      end: "קטנה",
    });
  });

  it("collapses names that differ only in the middle to the same two lines", () => {
    // Accepted limit: the whole name is one tap away and always spoken.
    const a = middleTruncate("Plan for the north house sale", line(9));
    expect(middleTruncate("Plan for the south house sale", line(9))).toEqual(a);
  });

  it("keeps the last word even when it has no letter or digit", () => {
    expect(middleTruncate("Summer holiday abroad with friends 🎉", line(8))?.end).toBe("🎉");
  });

  it("gives up when nothing fits, so the whole name is shown", () => {
    expect(middleTruncate(LONG, () => false)).toBeNull();
    expect(middleTruncate("   ", line(10))).toBeNull();
  });
});
