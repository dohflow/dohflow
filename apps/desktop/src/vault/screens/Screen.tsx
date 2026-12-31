import { useRef, type ReactNode } from "react";

import { useFocusHeadingOnArrival } from "@/lib/arrivalFocus";
import { SAFE_AREA_PADDING } from "@/lib/safeArea";

/// Centered single-card layout shared by the pre-vault screens.
///
/// `main` is a size container so the gutters inside it can give the column its room back. At the
/// largest system text size the screen, card and callout padding nest (each grows a little with the
/// type) and leave a sliver of a column, so on a narrow screen at that size the page gutter drops to a
/// hairline and its descendants (the card header and content, the warning callout) trim theirs with
/// `compact:@max-[15rem]:px-*` (personal-cfo-i93n3.25, Studio F3). A container query styles only the
/// container's descendants, so the page padding sits on a child of `main`, never on `main`. The
/// card's width cap sits on a further child with no padding of its own: a padded `max-w-md` box is
/// border-box, and would shrink the 28rem column on a desktop window. Desktop is unchanged.
/// On a compact screen (personal-cfo-i93n3.26, the vault access design) it also moves focus to the screen's
/// heading when the screen appears (`useFocusHeadingOnArrival`), and marks its controls for **48-point
/// targets** (`data-comfortable-targets`, see `globals.css`): the design asks for inputs and buttons of at
/// least 48 points here, above the 44-point floor every compact screen has. Neither applies to a desktop
/// window. The vault picker is not a `Screen` and does the same itself.
export function Screen({ children }: { children: ReactNode }) {
  const main = useRef<HTMLElement>(null);
  useFocusHeadingOnArrival(main);
  return (
    <div
      data-comfortable-targets=""
      className={`flex min-h-dvh flex-col bg-background ${SAFE_AREA_PADDING}`}
    >
      <main ref={main} className="@container flex flex-1 items-center justify-center">
        <div className="w-full p-6 compact:@max-[15rem]:p-1">
          <div className="mx-auto w-full max-w-md">{children}</div>
        </div>
      </main>
    </div>
  );
}
