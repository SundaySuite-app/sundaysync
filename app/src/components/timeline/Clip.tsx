import { memo } from "react";
import type { Strings } from "../../i18n";
import type { PrewarmStatus } from "../../state";
import { clipChrome } from "../../timeline/clipChrome";
import {
  formatTimecode,
  msToX,
  type TimelineView,
} from "../../timeline/geometry";
import { clipDrawing } from "../../timeline/hop";
import type { ClipSpan } from "../../timeline/laneLayout";
import { usePlayheadInsideSpan } from "../../timeline/playhead";
import type { TimeSource } from "../../timeline/recordingTime";
import { basename } from "../../types";
import type { Placement } from "../../types";
import { ClipStatus, useClipWaveform, WaveformCanvas } from "./WaveformCanvas";

/** How much of a clip stays label-free at its right end when the chrome slides. */
const LABEL_KEEP_PX = 36;

/**
 * One file, as a box on its sub-track. Position and width come from the shared
 * view state, so the clip's pixels are a pure function of zoom/pan — no
 * percentages, no "relative to the widest clip" arithmetic like the old lanes.
 *
 * Green means placed and quiet, orange means placed with something to say; the
 * §9.4 colour language (PluralEyes', kept) survives the rewrite unchanged, as
 * does the accessible name, which still reads the REAL `offset_seconds` rather
 * than the timeline-local milliseconds the box is drawn at.
 *
 * **Pre-sync (v0.4, D-061): `placement` is null.** The same box is drawn where the
 * file's own creation timestamp says it belongs, in a neutral tone that is
 * deliberately NOT the placed green — green is a claim the engine has not made
 * yet. It stays a `<button>` rather than becoming a `<div>` on
 * purpose: the element type is what React reconciles on, and a clip that swapped
 * tags at the sources→result boundary would tear down its own subtree (waveform
 * state included) at exactly the moment the timeline is supposed to be showing
 * continuity.
 *
 * **V05-W4b (D-070): it is no longer `disabled` before a sync.** The old rule was that a
 * clip with no placement had nothing to open, which was true while the only thing a click
 * could do was open a placement's detail dialog. What a click selects now is the FILE, and
 * a file exists in every phase — the preview panel shows its picture, its streams and its
 * reconstructed start with no sync in sight. `onSelect` therefore takes the path, not the
 * placement, and the invariant the note above actually argues for is untouched: the element
 * is a `<button>` in both phases and the tag never swaps.
 *
 * ## The `memo` is not the lever, and this note exists so nobody reaches for it again
 *
 * **Measured in V05-W5 (D-072), on a 400-clip drop:** a pan changes `left` on **every
 * single mounted clip** — 0 of them kept their previous value across one wheel notch — and
 * `Track` renders only `visibleClips`, so a clip that is off screen is not mounted at all.
 * There is no population the memo can skip: the visible ones all have genuinely new props,
 * and the invisible ones do not exist. The assertion is in
 * `e2e/timeline-scale.spec.ts` («a pan moves EVERY mounted clip»).
 *
 * The `memo` stays because it is still right for the props that DON'T move — `prewarm:file`
 * arriving for one file, a `t` that never changes — which is exactly why `analysisStatus`
 * and `timeSource` are passed as scalars rather than as the maps they come from. What it is
 * not is a fix for the cost of a pan; that cost is the number of mounted clips, and the
 * lever for it is the virtualization window and D-072's width threshold.
 */
export const Clip = memo(function Clip({
  t,
  span,
  roomPx,
  placement,
  view,
  durationUnknown = false,
  timeSource = null,
  offSession = false,
  analysisStatus = null,
  selected = false,
  onSelect,
}: {
  t: Strings;
  span: ClipSpan;
  /** How many pixels there are between this clip's start and the NEXT clip's start in the
   *  same lane — `Infinity` for the last clip in a row (D-091). A NUMBER rather than the
   *  neighbouring span, because this component is `memo`ised and a span object would be a
   *  fresh prop identity on every pan. The width yields to it; the start never does. */
  roomPx: number;
  /** Null before a sync has placed this file — see the note above. */
  placement: Placement | null;
  view: TimelineView;
  /** The outcome carries no duration for this file — see the `clip--nodur` note below. */
  durationUnknown?: boolean;
  /** Pre-sync only: which rung of the recording-time ladder positioned this file (D-067).
   *  Null after a sync, where the engine's own answer replaces every rung of it. Passed as
   *  one string rather than as the layout's map because this component is `memo`ised, and a
   *  map would be a fresh prop identity on every render of every clip. */
  timeSource?: TimeSource | null;
  /** Pre-sync only (D-071): this file carries a timestamp, from another day. */
  offSession?: boolean;
  /** Where the background pre-analysis is with this file (v0.4, D-062) — passed straight
   *  through to the waveform slot, which is the only thing that behaves differently. One
   *  file's status rather than the whole prewarm map on purpose: this component is
   *  `memo`ised, and a map would hand every clip a fresh prop on every `prewarm:file`
   *  event, re-rendering the entire timeline once per decoded file. */
  analysisStatus?: PrewarmStatus | null;
  /**
   * This is the marked clip (F, D-096) — the one the inspector column is describing.
   *
   * The selection has been a real fact since D-070 and had no mark on the timeline at all:
   * the panel filled and no box on screen said which one it was about. That was survivable
   * while a click was the only way to select — the operator's own finger was the mark — and
   * it stopped being survivable the moment «Kilder» could mark a clip the operator has never
   * seen, which is the whole of the other half of D-096.
   *
   * A boolean rather than the selected path, because this component is `memo`ised: a path
   * would hand all 386 clips a changed prop on every selection, where a boolean changes for
   * exactly the two that are entering and leaving the state.
   */
  selected?: boolean;
  /** Mark this clip. The argument is the FILE (D-070): the preview panel is about the file,
   *  and there is a file in every phase where there may not yet be a placement. */
  onSelect: (file: string) => void;
}) {
  const left = msToX(span.startMs, view);
  // Both the width and the "is there room to draw at all" question live in
  // `timeline/hop.ts` alongside the rest of a clip box's geometry, so a fade ghost drawn
  // from that module can never disagree with the clip it stands in for. The width is
  // clamped to `roomPx` there: a clip may be drawn shorter than its duration, never across
  // the next clip's start (D-091).
  const { width, hairline } = clipDrawing(
    (span.endMs - span.startMs) * view.pxPerMs,
    roomPx,
  );
  const name = basename(span.file);
  const hasWarnings = placement !== null && placement.warnings.length > 0;
  // Subscribed to the DERIVED boolean, so this re-renders when the playhead crosses this
  // clip's edge and not on any of the other 59 frames a second (`playhead.ts`).
  const underPlayhead = usePlayheadInsideSpan(span.startMs, span.endMs);
  // Zoomed in, a long clip starts far off the left edge — and its label would go
  // with it, leaving a row of anonymous coloured bars. Slide the label back to the
  // viewport edge instead, but never past the clip's own right end.
  //
  // V05-W1 (D-065): this is `padding-left` on the chrome row now, not a `translateX` on
  // the name. A transform slid ONE child across the box while its siblings stayed put,
  // which is how a filename ended up on top of a rebuild button; padding shrinks the flex
  // row from the left, so everything in it keeps its share of what is left.
  const labelShift = Math.max(0, Math.min(-left, width - LABEL_KEEP_PX));

  // The waveform's own state, and what it wants to say about itself. Held here rather than
  // inside the canvas component because the answer competes for pixels with the filename
  // (D-065), and the two have to be laid out by whoever can see both.
  const waveform = useClipWaveform({
    t,
    file: span.file,
    span,
    view,
    widthPx: width,
    analysisStatus,
  });
  const status = waveform.status;
  const chrome = clipChrome(width, status.kind);
  // Too narrow to say it in the box: the sentence moves to the slot's tooltip, next to the
  // filename, rather than being dropped or scribbled across three pixels.
  const slotTitle =
    status.kind !== "none" && chrome.status === "none"
      ? `${name} — ${status.label}`
      : undefined;

  // Stays a real `<button>` — S5's `TimelineView.onPointerDown` tells a clip click from a
  // background-pan gesture by `target.closest("button, select, label, .timeline__ruler")`,
  // so anything else here would silently turn every clip click into a pan-start instead.
  // That is also why the S4 regenerate affordance inside the waveform slot below is a
  // `role="button"` SPAN, not a nested `<button>`: the HTML parser un-nests a `<button>`
  // inside a `<button>` (the "in body" insertion mode has a dedicated rule for it), which
  // would silently break this component's own DOM, not just fail a validator.
  // A file with no `durations` entry has an endMs equal to its startMs, so it draws as the
  // MIN_CLIP_PX sliver — indistinguishable from a camera that recorded a fraction of a
  // second, and silently so (V03-S6, finding 15). It says what it is instead: in the
  // accessible name, in the tooltip, and as a dashed box the eye reads as "not a
  // measurement". The width is left alone on purpose — inventing one would be drawing a
  // duration the app does not know.
  //
  // V05-W3 (D-067/D-068/D-071) adds three more marks, all of them about *where the number
  // came from* rather than about the number:
  //   - `clip--est`  — the start is an estimate, from a lower rung of the ladder. Dashed
  //     top edge, reusing the vocabulary `clip--nodur` already taught the eye.
  //   - `clip--seq`  — there is no start at all; the box is here because of its filename's
  //     place in its device's sequence (D-068).
  //   - `clip--offsession` — there IS a timestamp and it belongs to another day (D-071).
  //
  // V06-R0 (D-080) adds the one mark that is NOT about the position: `clip--analysed`, this
  // file's own analysis has landed. Grey while it waits, blue when its bytes exist, green
  // when the engine has placed it — and it is a pre-sync mark only, because after a sync
  // every drawn clip has been analysed and a colour every box wears is not a colour.
  const estimated =
    timeSource !== null && timeSource !== "container" && timeSource !== "none";
  const sequential = timeSource === "none";
  // `placement === null &&` is not redundant with the map being emptied on `sync/done`: it
  // is what makes the two claims mutually exclusive BY CONSTRUCTION rather than by
  // agreement between two files. `state.ts` clears `prewarm` and sets the result phase in
  // the same dispatch, so the classes go `clip clip--pre clip--analysed` → `clip` in one
  // commit and there is no frame where a box is both blue and placed; this condition means
  // that stays true even if the map ever survived the transition.
  const analysed = placement === null && analysisStatus === "ready";
  const className = [
    "clip",
    // Too narrow to be a drawing (D-091). The class is what takes the padding, the label,
    // the waveform and the rounded corners off the box, so the 2 px tick the geometry asked
    // for is the 2 px tick the browser lays out. It is stated FIRST because it is a claim
    // about the box's form, not about its state: every state class below still applies, and
    // a hairline keeps wearing its state's colour — that is the whole reason it is visible.
    hairline ? "clip--hairline" : "",
    placement === null ? "clip--pre" : "",
    analysed ? "clip--analysed" : "",
    hasWarnings ? "clip--warn" : "",
    durationUnknown ? "clip--nodur" : "",
    estimated ? "clip--est" : "",
    sequential ? "clip--seq" : "",
    offSession ? "clip--offsession" : "",
    // Last, because it is the only class here that is about the OPERATOR rather than about
    // the file: every state above is something the app knows, and this is which one of them
    // is being looked at. The gold is the app's one word for «denne» — the same colour the
    // reference star and the pills' selection wear — so it must not be a fourth state
    // colour: it is a ring around the box, and the box keeps its own colour inside it.
    selected ? "clip--selected" : "",
  ]
    .filter(Boolean)
    .join(" ");
  // Pre-sync the name reads the file's OWN start on this timeline (or says there isn't
  // one) rather than an offset from a reference that has not been chosen yet — and, since
  // D-067, says which rung of the ladder produced it. "12:34, estimated from the file's
  // modification time" is a different claim from "12:34", and a screen reader that heard
  // only the second one would have been told a measurement.
  const sourceWords =
    timeSource === "bwf"
      ? t.presyncSourceBwf
      : timeSource === "filename"
        ? t.presyncSourceFilename
        : timeSource === "modified"
          ? t.presyncSourceModified
          : null;
  // WCAG 2.5.3, label in name: what a sighted operator reads on the box has to be in the
  // name a voice user says. When the status is drawn as words next to the filename, those
  // words join the filename here, in the order they stand on screen. The icon form and a
  // bare filename need nothing: the name already starts with the filename.
  const spokenName =
    !hairline && chrome.status === "text" && status.kind !== "none"
      ? `${name} ${status.label}`
      : name;
  const presyncLabel = sequential
    ? `${spokenName}, ${t.presyncSourceNone}`
    : sourceWords !== null
      ? `${spokenName}, ${t.presyncStart} ${formatTimecode(span.startMs)} — ${t.presyncStartEstimated}: ${sourceWords}`
      : `${spokenName}, ${t.presyncStart} ${formatTimecode(span.startMs)}`;
  const presyncName = offSession
    ? `${presyncLabel} — ${t.presyncOffSessionClip}`
    : presyncLabel;
  const baseLabel =
    placement !== null
      ? `${spokenName}, ${t.offsetLabel} ${placement.offset_seconds.toFixed(1)} s`
      : // D-080: the blue is a claim, and a claim made only in pixels is a claim half the
        // room cannot hear. Appended rather than replacing anything — where the start came
        // from and whether it is off-session are still the more important half of the
        // sentence, and this is the last word before the length note.
        analysed
        ? `${presyncName} — ${t.presyncAnalysed}`
        : presyncName;

  return (
    <button
      type="button"
      className={className}
      style={{ left: `${left}px`, width: `${width}px` }}
      // Enabled in every phase (D-070): what a click marks is the file, and the panel below
      // has something to say about a file whether or not the engine has placed it yet.
      onClick={() => onSelect(span.file)}
      // The identity the later "hop to the solved position" animation addresses a clip by
      // (V04-U3): the file is the one thing that is the same box before and after a sync.
      data-file={span.file}
      // The offset pattern is the §9.4 accessible name and stays exactly as it was; the
      // unknown-duration note is appended rather than replacing it.
      aria-label={
        durationUnknown ? `${baseLabel} — ${t.clipDurationUnknown}` : baseLabel
      }
      // "The playhead is inside this clip" — `aria-current="time"` is the one value in the
      // enumeration that means a temporal position, which is exactly what this is.
      aria-current={underPlayhead ? "time" : undefined}
      title={durationUnknown ? `${name} — ${t.clipDurationUnknown}` : name}
    >
      {/* Two layers, not two independently-placed children (D-065). The canvas draws
          itself in absolute pixels and cannot be a flex item; the name and the status must
          be flex items or they overlap — as they did, in a 3 px box, on all 386 clips of a
          wedding.

          A hairline renders NEITHER (D-091). Not as an optimisation: the padding that made
          a 3 px clip lay out at 12.8 px lives on `.clip__chrome` now, so the way a tick gets
          to be exactly two pixels wide is by not having a chrome row at all. The whole
          sentence is still on the button — `aria-label`, `title` — where a two-pixel box
          could never have carried it anyway. */}
      {hairline ? null : (
        <>
          <WaveformCanvas waveform={waveform} title={slotTitle} />
          {chrome.name !== "none" || chrome.status !== "none" ? (
            // `calc`, not a bare px: the base padding belongs to the stylesheet (it is the
            // chrome's inset from the box's edge) and the slide is added to it. An inline
            // `padding-left` in px would silently drop the base padding whenever the slide
            // was zero, which is most of the time.
            <span
              className="clip__chrome"
              style={{ paddingLeft: `calc(var(--clip-pad) + ${labelShift}px)` }}
            >
              {chrome.name !== "none" ? (
                <span className="clip__name">{name}</span>
              ) : null}
              {/* A word break for anything that reads the text instead of looking at it.
                  A flex row draws no box for it, so nothing moves. */}{" "}
              <ClipStatus status={status} mode={chrome.status} />
            </span>
          ) : null}
        </>
      )}
    </button>
  );
});
