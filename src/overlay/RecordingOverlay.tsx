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
  T3CodeProjectInfo,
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
  project_label: string | null;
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

const FolderMiniIcon: React.FC = () => (
  <svg viewBox="0 0 16 16" className="sproj-icon" aria-hidden="true">
    <path
      d="M2.2 4.4 C2.2 3.6 2.8 3 3.6 3 H6.3 L7.6 4.5 H12.4 C13.2 4.5 13.8 5.1 13.8 5.9 V11.4 C13.8 12.2 13.2 12.8 12.4 12.8 H3.6 C2.8 12.8 2.2 12.2 2.2 11.4 Z"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.4"
      strokeLinejoin="round"
    />
  </svg>
);

const ChevronIcon: React.FC<{ open: boolean }> = ({ open }) => (
  <svg
    viewBox="0 0 16 16"
    className={`sproj-chev ${open ? "open" : ""}`}
    aria-hidden="true"
  >
    <path
      d="M4.5 6.2 L8 9.8 L11.5 6.2"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.6"
      strokeLinecap="round"
      strokeLinejoin="round"
    />
  </svg>
);

const CheckMiniIcon: React.FC = () => (
  <svg viewBox="0 0 16 16" className="sproj-check" aria-hidden="true">
    <path
      d="M3.8 8.3 L6.6 11.1 L12.4 5.1"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.9"
      strokeLinecap="round"
      strokeLinejoin="round"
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
  const [projectLabel, setProjectLabel] = useState<string | null>(null);
  const [selectedProjectValue, setSelectedProjectValue] = useState<string>("");
  const [projects, setProjects] = useState<T3CodeProjectInfo[]>([]);
  const [projectPickerOpen, setProjectPickerOpen] = useState(false);
  const [includeScreenshots, setIncludeScreenshots] = useState(false);
  const [canCycleMode, setCanCycleMode] = useState(false);
  const [sentInfo, setSentInfo] = useState<OverlaySentPayload | null>(null);

  const [captureReady, setCaptureReady] = useState(false);
  const [modelLoading, setModelLoading] = useState(false);
  const [modelLoadSlow, setModelLoadSlow] = useState(false);
  const modelLoadTimerRef = useRef<ReturnType<typeof setTimeout>>();
  const [loadNoticeShown, setLoadNoticeShown] = useState(false);
  const [levels, setLevels] = useState<number[]>(Array(WAVE_BARS).fill(0));
  const [streamText, setStreamText] = useState<StreamTextEvent>({
    committed: "",
    tentative: "",
  });
  const [phase, setPhase] = useState<StreamPhase>("listening");
  const [workKind, setWorkKind] = useState<StreamWorkKind>("transcribing");
  const [elapsed, setElapsed] = useState(0);
  const [session, setSession] = useState(0);
  const [position, setPosition] = useState<"top" | "bottom">("bottom");
  const [overflowing, setOverflowing] = useState(false);
  const [notice, setNotice] = useState<Notice | null>(null);
  const [bannerWidth, setBannerWidth] = useState<number>();
  const noticeProbeRef = useRef<HTMLSpanElement>(null);
  const fadeTimerRef = useRef<ReturnType<typeof setTimeout>>();

  const smoothedLevelsRef = useRef<number[]>(Array(16).fill(0));
  const capRef = useRef<HTMLDivElement>(null);
  const pinnedRef = useRef(true);
  const direction = getLanguageDirection(i18n.language);

  const closeProjectPicker = () => {
    setProjectPickerOpen(false);
    void commands.setOverlayProjectPickerOpen(false);
  };

  useEffect(() => {
    const setupEventListeners = async () => {
      const unlistenMode = await listen<OverlayModePayload>(
        "overlay-mode",
        (event) => {
          setCaptureMode(event.payload.mode);
          setTargetThreadTitle(event.payload.thread_title);
          setProjectLabel(event.payload.project_label);
          setIncludeScreenshots(event.payload.include_screenshots);
          setCanCycleMode(event.payload.can_cycle);
        },
      );

      const unlistenSent = await listen<OverlaySentPayload>(
        "overlay-t3-sent",
        (event) => {
          clearTimeout(fadeTimerRef.current);
          setProjectPickerOpen(false);
          setSentInfo(event.payload);
        },
      );

      const unlistenNotice = await listen<Notice>("overlay-notice", (event) => {
        clearTimeout(fadeTimerRef.current);
        setProjectPickerOpen(false);
        setNotice(event.payload);
      });

      const unlistenShow = await listen("show-overlay", async (event) => {
        const overlayState = event.payload as OverlayState;
        clearTimeout(fadeTimerRef.current);
        if (!isNoticeState(overlayState)) setNotice(null);
        if (!isSentState(overlayState)) setSentInfo(null);
        setProjectPickerOpen(false);
        if (overlayState === "recording" || overlayState === "streaming") {
          setCaptureReady(false);
          smoothedLevelsRef.current = Array(16).fill(0);
          setLevels(Array(WAVE_BARS).fill(0));
          setStreamText({ committed: "", tentative: "" });
        }

        await syncLanguageFromSettings();
        try {
          const settings = await commands.getAppSettings();
          if (settings.status === "ok") {
            setPosition(
              settings.data.overlay_position === "top" ? "top" : "bottom",
            );
            setSelectedProjectValue(settings.data.t3_code_project ?? "");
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
          setSession((s) => s + 1);
        }
        setIsVisible(true);
      });

      const unlistenHide = await listen("hide-overlay", () => {
        setIsVisible(false);
        setCaptureReady(false);
        setProjectPickerOpen(false);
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
        if (payload.phase === "working") {
          setProjectPickerOpen(false);
          void commands.setOverlayProjectPickerOpen(false);
        }
        if (payload.kind) setWorkKind(payload.kind);
      });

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

  useEffect(() => {
    if (state !== "streaming" || !isVisible || !captureReady) return;
    const id = setInterval(() => setElapsed((e) => e + 1), 1000);
    return () => clearInterval(id);
  }, [state, isVisible, captureReady]);

  useLayoutEffect(() => {
    const el = capRef.current;
    if (!el) return;
    setOverflowing(el.scrollHeight > el.clientHeight + 1);
    if (pinnedRef.current) el.scrollTop = el.scrollHeight;
  }, [streamText]);

  useEffect(() => {
    if (modelLoadSlow && state === "streaming") setLoadNoticeShown(true);
  }, [modelLoadSlow, state, session]);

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

  useLayoutEffect(() => {
    const probe = noticeProbeRef.current;
    if (!probe) return;
    setBannerWidth(
      Math.ceil(probe.getBoundingClientRect().width) + NOTICE_PILL_CHROME,
    );
  }, [measuredBannerText, isVisible]);

  if (!isVisible && !shownNotice && !shownSent) return null;

  const handleStreamScroll = () => {
    const el = capRef.current;
    if (!el) return;
    pinnedRef.current = el.scrollHeight - el.scrollTop - el.clientHeight <= 16;
  };

  const handleCycleMode = (e: React.MouseEvent) => {
    e.stopPropagation();
    if (projectPickerOpen) {
      closeProjectPicker();
    }
    void commands.cycleActiveCaptureMode();
  };

  const handleToggleProjectPicker = async (e: React.MouseEvent) => {
    e.stopPropagation();
    if (projectPickerOpen) {
      closeProjectPicker();
      return;
    }
    void commands.setOverlayProjectPickerOpen(true);
    setProjectPickerOpen(true);
    try {
      const [list, settings] = await Promise.all([
        commands.listT3CodeProjects(),
        commands.getAppSettings(),
      ]);
      setProjects(list);
      if (settings.status === "ok") {
        setSelectedProjectValue(settings.data.t3_code_project ?? "");
      }
    } catch {
      // Keep previously loaded projects if lookup fails.
    }
  };

  const handlePickProject = async (
    e: React.MouseEvent,
    project: T3CodeProjectInfo,
  ) => {
    e.stopPropagation();
    const nextValue = project.is_scratch ? "" : project.workspace_root;
    setSelectedProjectValue(nextValue);
    setProjectLabel(project.title);
    closeProjectPicker();
    await commands.selectT3CodeProject(nextValue);
  };

  const isProjectSelected = (project: T3CodeProjectInfo) => {
    const current = selectedProjectValue.trim();
    if (!current) return project.is_scratch;
    return current === project.workspace_root || current === project.project_id;
  };

  const fmtTime = (s: number) =>
    `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;

  const transcribingLabel = modelLoading
    ? t("overlay.loadingModel")
    : t("overlay.transcribing");

  const isSpecialMode = captureMode !== "transcribe";
  const showProjectPill =
    captureMode === "t3_new_thread" ||
    (captureMode === "t3_continue_thread" && !targetThreadTitle);
  const modeClass = `mode-${captureMode}`;

  const modeLabel =
    captureMode === "post_process"
      ? t("overlay.modes.postProcess")
      : captureMode === "t3_new_thread"
        ? t("overlay.modes.t3NewThread")
        : captureMode === "t3_continue_thread"
          ? t("overlay.modes.t3ContinueThread")
          : t("overlay.modes.transcribe");

  const displayProjectName =
    projectLabel || t("settings.t3Code.project.useScratch");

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

  const renderProjectPill = (interactive: boolean) => {
    if (!showProjectPill) return null;
    if (interactive) {
      return (
        <button
          type="button"
          className={`sproj-chip ${projectPickerOpen ? "active" : ""}`}
          onClick={(e) => void handleToggleProjectPicker(e)}
          aria-label={t("overlay.selectProject")}
          title={t("overlay.selectProject")}
        >
          <FolderMiniIcon />
          <span className="sproj-text">{displayProjectName}</span>
          <ChevronIcon open={projectPickerOpen} />
        </button>
      );
    }
    return (
      <span className="sproj-chip sproj-static">
        <FolderMiniIcon />
        <span className="sproj-text">{displayProjectName}</span>
      </span>
    );
  };

  const projectPickerPanel = showProjectPill && projectPickerOpen && (
    <div className="sproj-panel" onClick={(e) => e.stopPropagation()}>
      <div className="sproj-list">
        {projects.length === 0 ? (
          <div className="sproj-empty">{t("overlay.noProjects")}</div>
        ) : (
          projects.map((project) => {
            const selected = isProjectSelected(project);
            return (
              <button
                key={project.project_id}
                type="button"
                className={`sproj-item ${selected ? "selected" : ""}`}
                onClick={(e) => void handlePickProject(e, project)}
              >
                <span className="sproj-item-l">
                  <FolderMiniIcon />
                  <span className="sproj-item-title">{project.title}</span>
                </span>
                {selected && <CheckMiniIcon />}
              </button>
            );
          })
        )}
      </div>
    </div>
  );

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

  // dot + optional mode & project pills (left) | waveform (center) | timer + cancel (right)
  const listeningRow = (
    showTimer: boolean,
    showCancel: boolean,
    showInlinePills: boolean,
  ) => (
    <div
      className={`sbase ${showInlinePills && isSpecialMode ? "sbase-tagged" : ""}`}
    >
      <div className="sbase-l">
        <span className={`sdot ${captureReady ? "ready" : "arming"}`} />
        {showInlinePills && renderModeChip(true)}
        {showInlinePills && renderProjectPill(true)}
      </div>
      {waveform}
      <div className="sbase-r">
        {showTimer && <span className="stimer">{fmtTime(elapsed)}</span>}
        {showCancel && cancelBtn}
      </div>
    </div>
  );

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
        {showProjectPill && renderProjectPill(interactive)}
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
    const noticeText =
      liveNotice && !hasText
        ? (noticeDisplay(liveNotice.code).explanation?.(t) ?? liveNotice.detail)
        : null;
    const loadingNotice =
      !liveNotice && !liveSent && modelLoadSlow && !working && !hasText;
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
            showProjectPill ? "has-project-pill" : ""
          } ${projectPickerOpen ? "picker-open" : ""} ${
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
          {projectPickerPanel}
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

  // ---- Minimal overlay ----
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
          showProjectPill ? "has-project-pill" : ""
        } ${projectPickerOpen ? "picker-open" : ""} ${
          working && isVisible ? "cworking" : ""
        } ${noticeClass}`}
        style={shownNotice || shownSent ? { width: bannerWidth } : undefined}
        onClick={dismissBanner}
      >
        {projectPickerPanel}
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
