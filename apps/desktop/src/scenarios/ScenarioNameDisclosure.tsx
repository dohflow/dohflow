/// The title block of the Delete scenario sheet (personal-cfo-i93n3.25). On a compact screen at an
/// accessibility text size, a name that needs more than two lines is collapsed under a short title,
/// with one button that shows all of it in place. Everywhere else it is the plain title.
import { useId, useLayoutEffect, useState } from "react";
import { ChevronDown, ChevronUp } from "lucide-react";

import { DialogTitle } from "@/components/ui/dialog";
import { useCompactLayout } from "@/lib/compact";
import { useLargeText } from "@/lib/largeText";
import { middleTruncate } from "@/lib/middleTruncate";

const NAME_STYLE = "text-sm font-medium [overflow-wrap:anywhere]";

type Lines = { start: string; end: string };

/// Measures `name` in the name style at the header's content width. `null` means "show the whole
/// title": the name takes two lines or fewer, or nothing can be measured yet. The style is the same
/// whatever the header shows now, so the answer cannot flip back and forth.
function collapse(header: HTMLElement, name: string): Lines | null {
  if (document.fonts?.status === "loading") return null;
  const style = getComputedStyle(header);
  const width =
    header.clientWidth - (parseFloat(style.paddingLeft) || 0) - (parseFloat(style.paddingRight) || 0);
  if (width <= 0) return null;
  const probe = document.createElement("div");
  probe.className = NAME_STYLE;
  probe.dir = "auto";
  probe.setAttribute("aria-hidden", "true");
  probe.style.cssText = `position:absolute;visibility:hidden;width:${width}px`;
  header.append(probe);
  const height = (text: string) => {
    probe.textContent = text;
    return probe.offsetHeight;
  };
  try {
    const line = height("x");
    // Half a line of slack, for fractional line heights.
    if (line <= 0 || height(name) <= 2.5 * line) return null;
    return middleTruncate(name, (text) => height(text) <= 1.5 * line);
  } finally {
    probe.remove();
  }
}

export function ScenarioNameDisclosure({ name }: { name: string }) {
  const compact = useCompactLayout();
  const largeText = useLargeText();
  const eligible = compact && largeText;
  // State, not a ref: the sheet is portalled, so the title mounts after this component's first effect.
  const [title, setTitle] = useState<HTMLHeadingElement | null>(null);
  const [lines, setLines] = useState<Lines | null>(null);
  const [expanded, setExpanded] = useState(false);
  const nameId = useId();

  useLayoutEffect(() => {
    const header = title?.parentElement;
    if (!eligible || !header) return;
    const measure = () => setLines(collapse(header, name));
    measure();
    // A rotation, or a text size changed in Settings while the app was in the background.
    window.addEventListener("resize", measure);
    window.addEventListener("focus", measure);
    document.addEventListener("visibilitychange", measure);
    document.fonts?.addEventListener("loadingdone", measure);
    const observer = typeof ResizeObserver === "undefined" ? null : new ResizeObserver(measure);
    observer?.observe(header);
    return () => {
      window.removeEventListener("resize", measure);
      window.removeEventListener("focus", measure);
      document.removeEventListener("visibilitychange", measure);
      document.fonts?.removeEventListener("loadingdone", measure);
      observer?.disconnect();
    };
  }, [eligible, name, title]);

  const shown = eligible ? lines : null;
  const Chevron = expanded ? ChevronUp : ChevronDown;
  return (
    <>
      <DialogTitle ref={setTitle}>
        {shown ? (
          <>
            {/* The dialog is named by its title, so the whole name stays in it, unseen. */}
            Delete scenario?<span className="sr-only"> {name}</span>
          </>
        ) : (
          <>Delete “{name}”?</>
        )}
      </DialogTitle>
      {shown && (
        <button
          type="button"
          aria-expanded={expanded}
          aria-controls={nameId}
          className="flex w-full flex-col items-start gap-1 border-b pb-2 text-left focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
          // A tap must not move focus: WebKit's default would hand it to the dialog.
          onMouseDown={(event) => event.preventDefault()}
          onClick={() => setExpanded((was) => !was)}
        >
          <span className="sr-only">{name}, </span>
          <span id={nameId} aria-hidden="true" className={`w-full ${NAME_STYLE}`}>
            {expanded ? (
              <span data-name-line dir="auto" className="block">
                {name}
              </span>
            ) : (
              <>
                <span data-name-line dir="auto" className="block">
                  {shown.start}
                </span>
                <span data-name-line dir="auto" className="block">
                  {shown.end}
                </span>
              </>
            )}
          </span>
          <span className="flex items-center gap-1 text-xs font-medium text-primary">
            {expanded ? "Show less" : "Full name"}
            <Chevron aria-hidden className="size-4" />
          </span>
        </button>
      )}
    </>
  );
}
