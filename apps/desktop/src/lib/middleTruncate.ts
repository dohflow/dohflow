/// Shortens a name to two lines: its beginning and an ellipsis, then its ending
/// (personal-cfo-i93n3.25). Names that differ at their end stay apart. No layout happens here: the
/// caller says what fits on one line, so the answer follows the measured width, never a character
/// count.

const ELLIPSIS = "…";

/// The shortest cut of `text` that is still wanted, from one side. `cuts` are offsets into `text`,
/// ordered from the longest piece to the shortest.
function longest(cuts: number[], piece: (cut: number) => string, fits: (text: string) => boolean) {
  return cuts.find((cut) => fits(piece(cut))) ?? null;
}

const hasLetterOrDigit = (word: string) => /[\p{L}\p{N}]/u.test(word);

/// The two lines, or `null` when they cannot be made (nothing fits, or there is nothing to split): the
/// whole name is then shown.
export function middleTruncate(
  name: string,
  fits: (line: string) => boolean,
): { start: string; end: string } | null {
  const words = Array.from(name.matchAll(/\S+/g), (match) => ({
    text: match[0],
    from: match.index,
    to: match.index + match[0].length,
  }));
  const last = words[words.length - 1];
  if (last === undefined) return null;
  // Offsets between graphemes, so that an emoji or a combining mark is never cut in half.
  const boundaries = Array.from(new Intl.Segmenter().segment(name), (segment) => segment.index);

  // The ending first: whole trailing words, at least the last one.
  const tail = (from: number) => name.slice(from, last.to);
  const wordStarts = words.map((word) => word.from);
  let endFrom = longest(wordStarts, tail, fits);
  if (endFrom !== null) {
    // A leading dash or other separator says nothing on its own line.
    const kept = words.find(
      (word) => word.from >= (endFrom as number) && (hasLetterOrDigit(word.text) || word === last),
    );
    endFrom = kept!.from;
  } else {
    endFrom = longest(
      boundaries.filter((at) => at > last.from && at < last.to),
      tail,
      fits,
    );
  }
  if (endFrom === null) return null;
  const limit = endFrom;

  // Then the beginning, from what is left before the ending.
  const head = (to: number) => `${name.slice(0, to).trim()}${ELLIPSIS}`;
  const first = words[0]!;
  const startTo =
    longest(
      words
        .map((word) => word.to)
        .filter((to) => to <= limit)
        .reverse(),
      head,
      fits,
    ) ??
    longest(
      boundaries.filter((at) => at > first.from && at < first.to && at <= limit).reverse(),
      head,
      fits,
    );
  if (startTo === null) return null;

  return { start: head(startTo), end: tail(endFrom) };
}
