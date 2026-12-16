import { listen } from "@tauri-apps/api/event";
import React, { useEffect, useLayoutEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import "./RecordingOverlay.css";
import { commands, events } from "@/bindings";
import type {
  Notice,
  StreamPhase,
  StreamPhaseEvent,
  StreamTextEvent,
  StreamWorkKind,
} from "@/bindings";
import { NoticeBadgeIcon } from "@/components/icons/NoticeBadgeIcon";
import i18n, { syncLanguageFromSettings } from "@/i18n";
import { noticeDisplay } from "@/lib/notices";
import type { ModelStateEvent } from "@/lib/types/events";
import { getLanguageDirection } from "@/lib/utils/rtl";

type OverlayState =
  | "recording"
  | "streaming"
  | "transcribing"
  | "processing"
  | "sending_t3"
  | "sent_t3"
  | "live_sent_t3"
  | "notice"
  | "live_notice";

type CaptureMode =
  | "transcribe"
  | "post_process"
  | "t3_new_thread"
  | "t3_continue_thread";

interface OverlayModePayload {
  mode: CaptureMode;
  thread_title: string | null;
  include_screenshots: boolean;
  can_cycle: boolean;
}

interface OverlaySentPayload {
  created_new: boolean;
  thread_title: string | null;
  screenshot_count: number;
}

const isNoticeState = (state: OverlayState) =>
  state === "notice" || state === "live_notice";

const isSentState = (state: OverlayState) =>
  state === "sent_t3" || state === "live_sent_t3";

// Number of reactive bars in the waveform (the simple, smoothed style shared by
// every overlay form). Mic levels arrive as 16 FFT buckets; we take the first N.
const WAVE_BARS = 9;

// Only call out a model load in the Live preview once it has run this long.
// Warm loads finish in well under this (~0.2s on Apple Silicon, ~1.5s on a
// Windows CPU backend), so the common case never flashes a loading notice while
// the user is speaking; cold loads can take 40s+.
const SLOW_MODEL_LOAD_MS = 2000;

// Matches the delay in `hide_recording_overlay`, so a notice can fade out.
const OVERLAY_FADE_MS = 300;

// 13px padding on each side, the 16px badge and its 7px gap.
const NOTICE_PILL_CHROME = 49;

const ModeIcon: React.FC<{ mode: CaptureMode }> = ({ mode }) => {
  if (mode === "post_process") {
    return (
      <svg viewBox="0 0 16 16" className="smode-icon" aria-hidden="true">
        <path
          d="M8 1.8 L9.45 6.05 L13.7 7.5 L9.45 8.95 L8 13.2 L6.55 8.95 L2.3 7.5 L6.55 6.05 Z"
          fill="currentColor"
        />
      </svg>
    );
  }
  if (mode === "t3_new_thread") {
    return (
      <svg viewBox="0 0 16 16" className="smode-icon" aria-hidden="true">
        <path
          d="M8 3.2 V12.8 M3.2 8 H12.8"
          stroke="currentColor"
          strokeWidth="1.9"
          strokeLinecap="round"
        />
      </svg>
    );
  }
  if (mode === "t3_continue_thread") {
    return (
      <svg viewBox="0 0 16 16" className="smode-icon" aria-hidden="true">
        <path
          d="M3.2 10.5 V7.8 C3.2 6.5 4.2 5.5 5.5 5.5 H12.4 M9.6 2.9 L12.6 5.5 L9.6 8.1"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.7"
          strokeLinecap="round"
          strokeLinejoin="round"
        />
      </svg>
    );
  }
  return null;
};

const ScreenBadgeIcon: React.FC = () => (
  <svg viewBox="0 0 16 16" className="smode-screen-icon" aria-hidden="true">
    <rect
      x="2"
      y="3"
      width="12"
      height="8.2"
      rx="1.5"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.4"
    />
    <path
      d="M5.8 13.4 H10.2"
      stroke="currentColor"
      strokeWidth="1.4"
      strokeLinecap="round"
    />
  </svg>
);

const SentCheckIcon: React.FC = () => (
  <svg viewBox="0 0 16 16" className="ssent-glyph" aria-hidden="true">
    <circle cx="8" cy="8" r="6.5" fill="currentColor" opacity="0.16" />
    <path
      d="M5.1 8.2 L7.1 10.2 L11.1 5.9"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.8"
      strokeLinecap="round"
      strokeLinejoin="round"
    />
  </svg>
);

const RecordingOverlay: React.FC = () => {
  const { t } = useTranslation();
  const [isVisible, setIsVisible] = useState(false);
  const [state, setState] = useState<OverlayState>("recording");
  const [captureMode, setCaptureMode] = useState<CaptureMode>("transcribe");
  const [targetThreadTitle, setTargetThreadTitle] = useState<string | null>(
    null,
  );
  const [includeScreenshots, setIncludeScreenshots] = useState(false);
  const [canCycleMode, setCanCycleMode] = useState(false);
  const [sentInfo, setSentInfo] = useState<OverlaySentPayload | null>(null);

  // `Stream::play()` returning does not mean hardware callbacks are flowing.
  // Stay visually in an arming state until the backend processes the first
  // actual microphone sample chunk.
  const [captureReady, setCaptureReady] = useState(false);
  // Recording starts while the model loads in the background. Say so, otherwise
  // a cold start looks like an empty Live preview that ignores speech, then a
  // hung "Transcribing..." spinner. Once recording stops, any in-flight load is
  // the wait, so the working label reflects it immediately; the Live notice
  // waits for the load to be slow so fast loads don't flash it mid-speech.
  const [modelLoading, setModelLoading] = useState(false);
  const [modelLoadSlow, setModelLoadSlow] = useState(false);
  const modelLoadTimerRef = useRef<ReturnType<typeof setTimeout>>();
  // Latched per Live session: once the loading notice has opened the panel, keep
  // it open after the load so it doesn't collapse and reopen when text arrives.
  const [loadNoticeShown, setLoadNoticeShown] = useState(false);
  const [levels, setLevels] = useState<number[]>(Array(WAVE_BARS).fill(0));
  const [streamText, setStreamText] = useState<StreamTextEvent>({
    committed: "",
    tentative: "",
  });
  const [phase, setPhase] = useState<StreamPhase>("listening");
  const [workKind, setWorkKind] = useState<StreamWorkKind>("transcribing");
  const [elapsed, setElapsed] = useState(0);
  // Bumped on each new streaming session so the Live card remounts fresh (replays
  // the pop-in, and never animates in from the previous panel's open size).
  const [session, setSession] = useState(0);
  // Overlay placement (top vs bottom of the screen). The Live panel grows downward
  // from a top overlay (oldest line under the pill) and upward from a bottom one.
  const [position, setPosition] = useState<"top" | "bottom">("bottom");
  // True once live text overflows the cap. A top overlay fades its top edge only
  // while overflowing, so the resting first line stays crisp flush under the pill.
  const [overflowing, setOverflowing] = useState(false);
  const [notice, setNotice] = useState<Notice | null>(null);
  const [bannerWidth, setBannerWidth] = useState<number>();
  const noticeProbeRef = useRef<HTMLSpanElement>(null);
  const fadeTimerRef = useRef<ReturnType<typeof setTimeout>>();

  const smoothedLevelsRef = useRef<number[]>(Array(16).fill(0));
  // Live-text scroll-back: the text region "sticks" to the newest line while the
  // user is at the bottom; if they scroll up to read history, auto-follow pauses
  // until they scroll back down.
  const capRef = useRef<HTMLDivElement>(null);
  const pinnedRef = useRef(true);
  const direction = getLanguageDirection(i18n.language);

  useEffect(() => {
    const setupEventListeners = async () => {
      const unlistenMode = await listen<OverlayModePayload>(
        "overlay-mode",
        (event) => {
          setCaptureMode(event.payload.mode);
          setTargetThreadTitle(event.payload.thread_title);
          setIncludeScreenshots(event.payload.include_screenshots);
          setCanCycleMode(event.payload.can_cycle);
        },
      );

      const unlistenSent = await listen<OverlaySentPayload>(
        "overlay-t3-sent",
        (event) => {
          clearTimeout(fadeTimerRef.current);
          setSentInfo(event.payload);
        },
      );

      const unlistenNotice = await listen<Notice>("overlay-notice", (event) => {
        clearTimeout(fadeTimerRef.current);
        setNotice(event.payload);
      });

      const unlistenShow = await listen("show-overlay", async (event) => {
        const overlayState = event.payload as OverlayState;
        clearTimeout(fadeTimerRef.current);
        if (!isNoticeState(overlayState)) setNotice(null);
        if (!isSentState(overlayState)) setSentInfo(null);
        // Reset synchronously before settings I/O. A fast microphone can emit
        // recording-ready while the awaits below are in flight; resetting after
        // them would overwrite that event and leave the overlay stuck arming.
        if (overlayState === "recording" || overlayState === "streaming") {
          setCaptureReady(false);
          smoothedLevelsRef.current = Array(16).fill(0);
          setLevels(Array(WAVE_BARS).fill(0));
          setStreamText({ committed: "", tentative: "" });
        }

        await syncLanguageFromSettings();
        // The Live panel flows downward from a top overlay and upward from a
        // bottom one; read the placement so the layout can flip to match.
        try {
          const settings = await commands.getAppSettings();
          if (settings.status === "ok") {
            setPosition(
              settings.data.overlay_position === "top" ? "top" : "bottom",
            );
          }
        } catch {
          // Keep the previous/default placement if settings can't be read.
        }
        setState(overlayState);
        if (overlayState === "streaming") {
          setPhase("listening");
          setWorkKind("transcribing");
          setElapsed(0);
          setLoadNoticeShown(false);
          setSession((s) => s + 1); // remount the card fresh for this session
        }
        setIsVisible(true);
      });

      const unlistenHide = await listen("hide-overlay", () => {
        setIsVisible(false);
        setCaptureReady(false);
        // A notice or confirmation keeps rendering while it fades. Dropping the
        // transcript here stops a later notice from showing an old session's text.
        clearTimeout(fadeTimerRef.current);
        fadeTimerRef.current = setTimeout(() => {
          setNotice(null);
          setSentInfo(null);
          setStreamText({ committed: "", tentative: "" });
        }, OVERLAY_FADE_MS);
      });

      const unlistenReady = await listen("recording-ready", () => {
        setElapsed(0);
        setCaptureReady(true);
      });

      const unlistenLevel = await listen<number[]>("mic-level", (event) => {
        const newLevels = event.payload as number[];
        // Exponential smoothing across the 16 buckets, then take the first N
        // bars for the shared waveform.
        const smoothed = smoothedLevelsRef.current.map((prev, i) => {
          const target = newLevels[i] || 0;
          return prev * 0.7 + target * 0.3;
        });
        smoothedLevelsRef.current = smoothed;
        setLevels(smoothed.slice(0, WAVE_BARS));
      });

      const unlistenStream = await events.streamTextEvent.listen((event) => {
        setStreamText(event.payload);
      });

      const unlistenPhase = await events.streamPhaseEvent.listen((event) => {
        const payload: StreamPhaseEvent = event.payload;
        setPhase(payload.phase);
        if (payload.kind) setWorkKind(payload.kind);
      });

      // The backend ends every `loading_started` with exactly one of completed
      // or failed, so only those end a load. Other events (e.g. `unloaded` from
      // the idle watcher) aren't ordered against an in-flight load and must not
      // clear it.
      const unlistenModel = await listen<ModelStateEvent>(
        "model-state-changed",
        (event) => {
          const type = event.payload.event_type;
          if (type === "loading_started") {
            clearTimeout(modelLoadTimerRef.current);
            setModelLoading(true);
            setModelLoadSlow(false);
            modelLoadTimerRef.current = setTimeout(
              () => setModelLoadSlow(true),
              SLOW_MODEL_LOAD_MS,
            );
          } else if (
            type === "loading_completed" ||
            type === "loading_failed"
          ) {
            clearTimeout(modelLoadTimerRef.current);
            setModelLoading(false);
            setModelLoadSlow(false);
          }
        },
      );

      return () => {
        unlistenMode();
        unlistenSent();
        unlistenNotice();
        unlistenShow();
        unlistenHide();
        unlistenReady();
        unlistenLevel();
        unlistenStream();
        unlistenPhase();
        unlistenModel();
        clearTimeout(modelLoadTimerRef.current);
        clearTimeout(fadeTimerRef.current);
      };
    };

    setupEventListeners();
  }, []);

  // Elapsed capture timer starts only once microphone samples are flowing.
  useEffect(() => {
    if (state !== "streaming" || !isVisible || !captureReady) return;
    const id = setInterval(() => setElapsed((e) => e + 1), 1000);
    return () => clearInterval(id);
  }, [state, isVisible, captureReady]);

  // Stick to the bottom as text streams in — but only while pinned, so a user who
  // has scrolled up to read history isn't yanked back down by the next chunk.
  useLayoutEffect(() => {
    const el = capRef.current;
    if (!el) return;
    // Fade the top edge only once text actually overflows the cap.
    setOverflowing(el.scrollHeight > el.clientHeight + 1);
    if (pinnedRef.current) el.scrollTop = el.scrollHeight;
  }, [streamText]);

  // `session` re-runs this when a new Live session starts mid-load (e.g. a
  // retry during a cold load), since the reset doesn't change the other deps.
  useEffect(() => {
    if (modelLoadSlow && state === "streaming") setLoadNoticeShown(true);
  }, [modelLoadSlow, state, session]);

  // Each fresh streaming session starts pinned to the bottom, fade cleared.
  useEffect(() => {
    pinnedRef.current = true;
    setOverflowing(false);
  }, [session]);

  const shownNotice = notice && isNoticeState(state) ? notice : null;
  const shownSent = sentInfo && isSentState(state) ? sentInfo : null;
  const noticeTitle = shownNotice
    ? t(noticeDisplay(shownNotice.code).title)
    : "";
  const sentTitle = shownSent
    ? shownSent.created_new
      ? t("overlay.sentNewT3")
      : t("overlay.sentContinueT3")
    : "";
  const measuredBannerText = shownNotice ? noticeTitle : sentTitle;

  // CSS can't animate to an intrinsic width, so a notice/sent pill gets a measured one.
  useLayoutEffect(() => {
    const probe = noticeProbeRef.current;
    if (!probe) return;
    setBannerWidth(
      Math.ceil(probe.getBoundingClientRect().width) + NOTICE_PILL_CHROME,
    );
  }, [measuredBannerText, isVisible]);

  if (!isVisible && !shownNotice && !shownSent) return null;

  // Re-pin when the user is within ~a line of the bottom; unpin otherwise.
  const handleStreamScroll = () => {
    const el = capRef.current;
    if (!el) return;
    pinnedRef.current = el.scrollHeight - el.scrollTop - el.clientHeight <= 16;
  };

  const handleCycleMode = (e: React.MouseEvent) => {
    e.stopPropagation();
    void commands.cycleActiveCaptureMode();
  };

  const fmtTime = (s: number) =>
    `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;

  const transcribingLabel = modelLoading
    ? t("overlay.loadingModel")
    : t("overlay.transcribing");

  const isSpecialMode = captureMode !== "transcribe";
  const modeClass = `mode-${captureMode}`;

  const modeLabel =
    captureMode === "post_process"
      ? t("overlay.modes.postProcess")
      : captureMode === "t3_new_thread"
        ? t("overlay.modes.t3NewThread")
        : captureMode === "t3_continue_thread"
          ? t("overlay.modes.t3ContinueThread")
          : t("overlay.modes.transcribe");

  const renderModeChip = (interactive: boolean) => {
    if (!isSpecialMode) return null;
    if (interactive && canCycleMode) {
      return (
        <button
          type="button"
          className="smode-chip smode-interactive"
          onClick={handleCycleMode}
          aria-label={t("overlay.cycleMode")}
          title={t("overlay.cycleMode")}
        >
          <ModeIcon mode={captureMode} />
          <span className="smode-text">{modeLabel}</span>
          {includeScreenshots && <ScreenBadgeIcon />}
        </button>
      );
    }
    return (
      <span className="smode-chip">
        <ModeIcon mode={captureMode} />
        <span className="smode-text">{modeLabel}</span>
        {includeScreenshots && <ScreenBadgeIcon />}
      </span>
    );
  };

  // ---- Shared building blocks (one visual language for every overlay form) ----
  const waveform = (
    <div className={`swave ${captureReady ? "ready" : "arming"}`}>
      {levels.map((v, i) => (
        <i
          key={i}
          style={{
            height: `${Math.max(3, Math.min(18, 3 + Math.pow(v, 0.7) * 15))}px`,
          }}
        />
      ))}
    </div>
  );

  const cancelBtn = (
    <button
      className="sx"
      aria-label={t("tray.cancel")}
      onClick={() => commands.cancelOperation()}
    >
      <svg viewBox="0 0 16 16" aria-hidden="true">
        <path
          d="M4 4 L12 12 M12 4 L4 12"
          stroke="currentColor"
          strokeWidth="1.6"
          strokeLinecap="round"
        />
      </svg>
    </button>
  );

  // dot + optional mode badge (left) | waveform (center) | timer + cancel (right)
  const listeningRow = (
    showTimer: boolean,
    showCancel: boolean,
    showInlineModeChip: boolean,
  ) => (
    <div
      className={`sbase ${showInlineModeChip && isSpecialMode ? "sbase-tagged" : ""}`}
    >
      <div className="sbase-l">
        <span className={`sdot ${captureReady ? "ready" : "arming"}`} />
        {showInlineModeChip && renderModeChip(true)}
      </div>
      {waveform}
      <div className="sbase-r">
        {showTimer && <span className="stimer">{fmtTime(elapsed)}</span>}
        {showCancel && cancelBtn}
      </div>
    </div>
  );

  // spinner (left) | label (center) | cancel (right)
  const workingRow = (label: string, showCancel: boolean) => (
    <div className="sbase">
      <div className="sbase-l">
        <span className="sspinner" />
      </div>
      <span className="swork-label">{label}</span>
      <div className="sbase-r">{showCancel && cancelBtn}</div>
    </div>
  );

  const noticeRow = (
    <div className="sbase snotice">
      <NoticeBadgeIcon className="nglyph" />
      <span className="nlabel">{noticeTitle}</span>
    </div>
  );

  const sentRow = (
    <div className="sbase snotice">
      <SentCheckIcon />
      <span className="nlabel">{sentTitle}</span>
    </div>
  );

  const bannerProbe = (shownNotice || shownSent) && (
    <span ref={noticeProbeRef} className="nlabel nprobe" aria-hidden="true">
      {measuredBannerText}
    </span>
  );

  const noticeClass = shownNotice
    ? `cnotice level-${shownNotice.level}`
    : shownSent
      ? "cnotice csent"
      : "";

  const dismissBanner =
    shownNotice || shownSent
      ? () => commands.dismissOverlayNotice()
      : undefined;

  const renderLiveModeBar = (interactive: boolean) => {
    if (!isSpecialMode) return null;
    return (
      <div className="smode-bar">
        <div className="smode-bar-l">
          {renderModeChip(interactive)}
          {captureMode === "t3_continue_thread" && targetThreadTitle && (
            <span className="smode-bar-thread">{targetThreadTitle}</span>
          )}
        </div>
      </div>
    );
  };

  // ---- Live overlay: a pill that sculpts open into a panel ----
  const liveNotice = state === "live_notice" ? shownNotice : null;
  const liveSent = state === "live_sent_t3" ? shownSent : null;
  if (state === "streaming" || liveNotice || liveSent) {
    const hasText =
      streamText.committed.length > 0 || streamText.tentative.length > 0;
    const working = !liveNotice && !liveSent && phase === "working";
    const isListeningLive = !liveNotice && !liveSent && !working;
    // A notice keeps the transcript; with none, the panel explains the notice.
    const noticeText =
      liveNotice && !hasText
        ? (noticeDisplay(liveNotice.code).explanation?.(t) ?? liveNotice.detail)
        : null;
    // While listening, a slow model load opens the panel with a notice where the
    // text would be, so speech that isn't transcribing yet doesn't look ignored.
    const loadingNotice =
      !liveNotice && !liveSent && modelLoadSlow && !working && !hasText;
    // Keep the panel open whenever there's text — even while finalizing — so the
    // transcript stays put under a working spinner instead of collapsing and
    // squishing the text mid-stream. Only fall back to the small working pill
    // when there was no text to preserve.
    const open = liveNotice
      ? hasText || !!noticeText
      : liveSent
        ? hasText
        : hasText || loadingNotice || (loadNoticeShown && !working);
    const collapsed = working && !hasText;

    const liveWorkLabel =
      workKind === "polishing"
        ? t("overlay.processing")
        : workKind === "sendingtot3"
          ? t("overlay.sendingToT3")
          : transcribingLabel;

    return (
      <div dir={direction} className={`ov-stage ${position}`}>
        {bannerProbe}
        <div
          key={session}
          className={`scard ${modeClass} ${isSpecialMode ? "has-mode" : ""} ${
            open ? "open" : ""
          } ${collapsed ? "working" : ""} ${
            isVisible ? "" : "leaving"
          } ${noticeClass}`}
          style={
            (liveNotice || liveSent) && !open
              ? { width: bannerWidth }
              : undefined
          }
          onClick={dismissBanner}
        >
          <div className="stext">
            <div className="stext-clip">
              {open && renderLiveModeBar(isListeningLive)}
              <div
                className={`stext-cap ${overflowing ? "overflowing" : ""}`}
                ref={capRef}
                onScroll={handleStreamScroll}
              >
                <p>
                  {loadingNotice && (
                    <span className="sloading">
                      {t("overlay.loadingModel")}
                    </span>
                  )}
                  {noticeText && <span className="ndetail">{noticeText}</span>}
                  <span className="committed">
                    {streamText.committed ? streamText.committed + " " : ""}
                  </span>
                  <span className="tentative">{streamText.tentative}</span>
                  {/* Drop the blinking caret once finalizing — it's no longer
                      capturing, and a static spinner conveys the work. */}
                  {!working && !loadingNotice && !liveNotice && !liveSent && (
                    <span className="scaret" />
                  )}
                </p>
              </div>
            </div>
          </div>
          {liveNotice
            ? noticeRow
            : liveSent
              ? sentRow
              : working
                ? workingRow(liveWorkLabel, true)
                : listeningRow(open, true, !open)}
        </div>
      </div>
    );
  }

  // ---- Minimal overlay: exactly one row at a time — waveform (recording), or a
  // spinner + label (transcribing / processing / sending_t3). Never both.
  const working =
    state === "transcribing" ||
    state === "processing" ||
    state === "sending_t3";
  const workLabel =
    state === "processing"
      ? t("overlay.processing")
      : state === "sending_t3"
        ? t("overlay.sendingToT3")
        : transcribingLabel;

  return (
    <div
      dir={direction}
      className={`ov-stage ${position} ov-fade ${isVisible ? "show" : ""}`}
    >
      {bannerProbe}
      <div
        className={`scard compact ${modeClass} ${isSpecialMode ? "has-mode" : ""} ${
          working && isVisible ? "cworking" : ""
        } ${noticeClass}`}
        style={shownNotice || shownSent ? { width: bannerWidth } : undefined}
        onClick={dismissBanner}
      >
        {shownNotice
          ? noticeRow
          : shownSent
            ? sentRow
            : working
              ? workingRow(workLabel, true)
              : listeningRow(false, true, true)}
      </div>
    </div>
  );
};

export default RecordingOverlay;
