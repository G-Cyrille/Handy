import React, { useCallback, useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { listen } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";
import {
  CornerDownRight,
  ExternalLink,
  FolderOpen,
  Plus,
  RefreshCcw,
  RotateCcw,
  Sparkles,
} from "lucide-react";
import {
  commands,
  type PostProcessActionMode,
  type T3CodeProjectInfo,
  type T3CodeStatus,
  type T3CodeThreadInfo,
  type T3CodeThreadUpdatedEvent,
} from "@/bindings";
import { useSettings } from "@/hooks/useSettings";
import { SettingContainer, SettingsGroup, ToggleSwitch } from "@/components/ui";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { Input } from "@/components/ui/Input";
import { ShortcutInput } from "../ShortcutInput";

const ACTION_MODES: {
  value: PostProcessActionMode;
  labelKey: string;
  Icon: React.ComponentType<{ className?: string }>;
}[] = [
  {
    value: "post_process",
    labelKey: "settings.t3Code.activeMode.options.postProcess",
    Icon: Sparkles,
  },
  {
    value: "t3_new_thread",
    labelKey: "settings.t3Code.activeMode.options.t3NewThread",
    Icon: Plus,
  },
  {
    value: "t3_continue_thread",
    labelKey: "settings.t3Code.activeMode.options.t3ContinueThread",
    Icon: CornerDownRight,
  },
];

export const T3CodeSettings: React.FC = () => {
  const { t } = useTranslation();
  const { getSetting, updateSetting, refreshSettings, isUpdating } =
    useSettings();

  const activeActionMode =
    getSetting("post_process_action_mode") ?? "post_process";
  const projectSetting = getSetting("t3_code_project") ?? "";
  const includeScreenshots = getSetting("t3_code_include_screenshots") ?? true;
  const openAfterSend = getSetting("t3_code_open_after_send") ?? false;
  const cliPathSetting = getSetting("t3_code_cli_path") ?? "";
  const providerSetting = getSetting("t3_code_provider") ?? "";
  const modelSetting = getSetting("t3_code_model") ?? "";
  const lastThreadId = getSetting("t3_code_last_thread_id") ?? "";
  const lastThreadTitle = getSetting("t3_code_last_thread_title") ?? "";
  const lastThreadLink = getSetting("t3_code_last_thread_link") ?? "";

  const [projectDraft, setProjectDraft] = useState(projectSetting);
  const [cliPathDraft, setCliPathDraft] = useState(cliPathSetting);
  const [providerDraft, setProviderDraft] = useState(providerSetting);
  const [modelDraft, setModelDraft] = useState(modelSetting);
  const [status, setStatus] = useState<T3CodeStatus | null>(null);
  const [projects, setProjects] = useState<T3CodeProjectInfo[]>([]);
  const [isCheckingStatus, setIsCheckingStatus] = useState(false);

  useEffect(() => {
    setProjectDraft(projectSetting);
  }, [projectSetting]);

  useEffect(() => {
    setCliPathDraft(cliPathSetting);
  }, [cliPathSetting]);

  useEffect(() => {
    setProviderDraft(providerSetting);
  }, [providerSetting]);

  useEffect(() => {
    setModelDraft(modelSetting);
  }, [modelSetting]);

  const loadStatus = useCallback(async () => {
    setIsCheckingStatus(true);
    try {
      const [result, projectList] = await Promise.all([
        commands.getT3CodeStatus(),
        commands.listT3CodeProjects(),
      ]);
      setStatus(result);
      setProjects(projectList);
    } finally {
      setIsCheckingStatus(false);
    }
  }, []);

  useEffect(() => {
    void loadStatus();
  }, [loadStatus, projectSetting, cliPathSetting]);

  useEffect(() => {
    let unlistenThread: (() => void) | undefined;
    let unlistenMode: (() => void) | undefined;
    let unlistenProject: (() => void) | undefined;
    const setup = async () => {
      unlistenThread = await listen<T3CodeThreadUpdatedEvent>(
        "t3-code-thread-updated",
        () => {
          void refreshSettings();
          void loadStatus();
        },
      );
      unlistenMode = await listen<PostProcessActionMode>(
        "post-process-action-mode-changed",
        () => {
          void refreshSettings();
        },
      );
      unlistenProject = await listen<string>("t3-code-project-changed", () => {
        void refreshSettings();
        void loadStatus();
      });
    };
    void setup();
    return () => {
      unlistenThread?.();
      unlistenMode?.();
      unlistenProject?.();
    };
  }, [refreshSettings, loadStatus]);

  const handleProjectCommit = async (next: string) => {
    const trimmed = next.trim();
    if (trimmed === projectSetting) return;
    await updateSetting("t3_code_project", trimmed);
  };

  const handleBrowseProject = async () => {
    const selected = await open({
      directory: true,
      multiple: false,
      defaultPath: projectSetting || status?.default_scratch_path,
    });
    if (typeof selected === "string" && selected.trim()) {
      setProjectDraft(selected);
      await updateSetting("t3_code_project", selected);
    }
  };

  const handleUseScratch = async () => {
    setProjectDraft("");
    await updateSetting("t3_code_project", "");
  };

  const handleSelectThread = async (thread: T3CodeThreadInfo) => {
    await commands.selectT3CodeThread(
      thread.thread_id,
      thread.title,
      thread.link ?? null,
    );
    await refreshSettings();
  };

  const handleClearThread = async () => {
    await commands.clearT3CodeLastThread();
    await refreshSettings();
  };

  const handleOpenT3 = async () => {
    await commands.openT3CodeApp(lastThreadLink || null);
  };

  return (
    <div className="max-w-3xl w-full mx-auto space-y-6">
      <SettingsGroup title={t("settings.t3Code.shortcutsTitle")}>
        <SettingContainer
          title={t("settings.t3Code.activeMode.title")}
          description={t("settings.t3Code.activeMode.description")}
          descriptionMode="inline"
          layout="stacked"
          grouped={true}
        >
          <div className="grid grid-cols-3 gap-1.5 pt-1">
            {ACTION_MODES.map(({ value, labelKey, Icon }) => {
              const selected = activeActionMode === value;
              return (
                <button
                  key={value}
                  type="button"
                  disabled={isUpdating("post_process_action_mode")}
                  onClick={() =>
                    void updateSetting("post_process_action_mode", value)
                  }
                  className={`flex items-center justify-center gap-1.5 px-3 py-1.5 rounded-md border text-xs font-medium transition-colors cursor-pointer ${
                    selected
                      ? "border-logo-primary bg-logo-primary/15 text-text"
                      : "border-line bg-wash/60 text-ink-2 hover:text-text hover:bg-wash"
                  }`}
                >
                  <Icon className="w-3.5 h-3.5 shrink-0" />
                  <span className="truncate">{t(labelKey)}</span>
                </button>
              );
            })}
          </div>
        </SettingContainer>

        <ShortcutInput
          shortcutId="transcribe_with_post_process"
          grouped={true}
        />
      </SettingsGroup>

      <SettingsGroup title={t("settings.t3Code.targetTitle")}>
        <SettingContainer
          title={
            status === null || isCheckingStatus
              ? t("settings.t3Code.status.checking")
              : status.available
                ? t("settings.t3Code.status.connected")
                : t("settings.t3Code.status.unavailable")
          }
          description={
            status?.cli_path
              ? status.version
                ? `${status.cli_path} (${status.version})`
                : status.cli_path
              : t("settings.t3Code.cliPath.description")
          }
          descriptionMode="inline"
          layout="horizontal"
          grouped={true}
        >
          <div className="flex items-center gap-2">
            <span
              className={`w-2 h-2 rounded-full ${
                status === null || isCheckingStatus
                  ? "bg-ink-3"
                  : status.available
                    ? "bg-moss"
                    : "bg-error"
              }`}
              aria-hidden="true"
            />
            <Button
              variant="secondary"
              size="sm"
              onClick={() => void loadStatus()}
              disabled={isCheckingStatus}
              className="flex items-center gap-1.5"
            >
              <RefreshCcw
                className={`w-3.5 h-3.5 ${isCheckingStatus ? "animate-spin" : ""}`}
              />
              <span>{t("settings.t3Code.status.refresh")}</span>
            </Button>
          </div>
        </SettingContainer>

        {status?.project_error && (
          <Alert variant="warning" contained>
            {status.project_error}
          </Alert>
        )}

        <SettingContainer
          title={t("settings.t3Code.project.title")}
          description={t("settings.t3Code.project.description")}
          descriptionMode="tooltip"
          layout="stacked"
          grouped={true}
        >
          {projects.length > 0 && (
            <div className="flex flex-wrap gap-1.5 pt-1 pb-2">
              {projects.slice(0, 10).map((project) => {
                const selected =
                  projectSetting.trim() === ""
                    ? project.is_scratch
                    : projectSetting.trim() === project.workspace_root ||
                      projectSetting.trim() === project.project_id;
                return (
                  <button
                    key={project.project_id}
                    type="button"
                    disabled={isUpdating("t3_code_project")}
                    onClick={() => {
                      const next = project.is_scratch
                        ? ""
                        : project.workspace_root;
                      setProjectDraft(next);
                      void updateSetting("t3_code_project", next);
                    }}
                    className={`px-2.5 py-1 rounded-md border text-xs font-medium transition-colors cursor-pointer truncate max-w-[180px] ${
                      selected
                        ? "border-logo-primary bg-logo-primary/15 text-text"
                        : "border-line bg-wash/60 text-ink-2 hover:text-text hover:bg-wash"
                    }`}
                    title={project.workspace_root}
                  >
                    {project.title}
                  </button>
                );
              })}
            </div>
          )}
          <div className="flex items-center gap-2 pt-1">
            <Input
              type="text"
              value={projectDraft}
              onChange={(e) => setProjectDraft(e.target.value)}
              onBlur={() => void handleProjectCommit(projectDraft)}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  void handleProjectCommit(projectDraft);
                }
              }}
              placeholder={t("settings.t3Code.project.placeholder")}
              disabled={isUpdating("t3_code_project")}
              className="flex-1 min-w-0"
              variant="compact"
            />
            <Button
              variant="secondary"
              size="sm"
              onClick={() => void handleBrowseProject()}
              disabled={isUpdating("t3_code_project")}
              className="flex items-center gap-1.5 shrink-0"
            >
              <FolderOpen className="w-3.5 h-3.5" />
              <span>{t("settings.t3Code.project.browse")}</span>
            </Button>
            {projectSetting.trim() !== "" && (
              <Button
                variant="secondary"
                size="sm"
                onClick={() => void handleUseScratch()}
                disabled={isUpdating("t3_code_project")}
                className="shrink-0"
              >
                {t("settings.t3Code.project.useScratch")}
              </Button>
            )}
          </div>
        </SettingContainer>

        <ToggleSwitch
          checked={includeScreenshots}
          onChange={(enabled) =>
            void updateSetting("t3_code_include_screenshots", enabled)
          }
          isUpdating={isUpdating("t3_code_include_screenshots")}
          label={t("settings.t3Code.screenshots.title")}
          description={t("settings.t3Code.screenshots.description")}
          descriptionMode="tooltip"
          grouped={true}
        />

        <ToggleSwitch
          checked={openAfterSend}
          onChange={(enabled) =>
            void updateSetting("t3_code_open_after_send", enabled)
          }
          isUpdating={isUpdating("t3_code_open_after_send")}
          label={t("settings.t3Code.openAfterSend.title")}
          description={t("settings.t3Code.openAfterSend.description")}
          descriptionMode="tooltip"
          grouped={true}
        />

        <SettingContainer
          title={t("settings.t3Code.lastThread.title")}
          description={t("settings.t3Code.lastThread.description")}
          descriptionMode="tooltip"
          layout="stacked"
          grouped={true}
        >
          <div className="flex items-center justify-between gap-2 pt-1">
            <div className="min-w-0 flex-1">
              {lastThreadId ? (
                <div className="truncate text-sm font-medium text-text">
                  {lastThreadTitle || lastThreadId}
                </div>
              ) : (
                <div className="text-sm text-ink-3">
                  {t("settings.t3Code.lastThread.empty")}
                </div>
              )}
            </div>
            {lastThreadId && (
              <div className="flex items-center gap-1.5 shrink-0">
                <Button
                  variant="secondary"
                  size="sm"
                  onClick={() => void handleOpenT3()}
                  className="flex items-center gap-1"
                >
                  <ExternalLink className="w-3.5 h-3.5" />
                  <span>{t("settings.t3Code.lastThread.open")}</span>
                </Button>
                <Button
                  variant="secondary"
                  size="sm"
                  onClick={() => void handleClearThread()}
                  className="flex items-center gap-1"
                >
                  <RotateCcw className="w-3.5 h-3.5" />
                  <span>{t("settings.t3Code.lastThread.clear")}</span>
                </Button>
              </div>
            )}
          </div>
        </SettingContainer>

        {status?.available && (
          <SettingContainer
            title={t("settings.t3Code.recentThreads.title")}
            description={t("settings.t3Code.recentThreads.description")}
            descriptionMode="tooltip"
            layout="stacked"
            grouped={true}
          >
            {status.recent_threads.length === 0 ? (
              <p className="text-xs text-ink-3 pt-1">
                {t("settings.t3Code.recentThreads.empty")}
              </p>
            ) : (
              <div className="flex flex-col gap-1 pt-1 max-h-48 overflow-y-auto">
                {status.recent_threads.map((thread) => {
                  const isActive = thread.thread_id === lastThreadId;
                  return (
                    <button
                      key={thread.thread_id}
                      type="button"
                      onClick={() => void handleSelectThread(thread)}
                      className={`w-full text-left px-2.5 py-1.5 rounded-md border transition-colors cursor-pointer flex items-center justify-between gap-2 ${
                        isActive
                          ? "border-logo-primary bg-logo-primary/10 text-text"
                          : "border-line hover:bg-wash text-ink-2 hover:text-text"
                      }`}
                    >
                      <span className="text-sm truncate">{thread.title}</span>
                      {isActive && (
                        <span className="text-xs font-medium text-moss shrink-0">
                          {t("settings.t3Code.recentThreads.activeBadge")}
                        </span>
                      )}
                    </button>
                  );
                })}
              </div>
            )}
          </SettingContainer>
        )}
      </SettingsGroup>

      <SettingsGroup title={t("settings.t3Code.advancedTitle")}>
        <SettingContainer
          title={t("settings.t3Code.cliPath.title")}
          description={t("settings.t3Code.cliPath.description")}
          descriptionMode="tooltip"
          layout="horizontal"
          grouped={true}
        >
          <Input
            type="text"
            value={cliPathDraft}
            onChange={(e) => setCliPathDraft(e.target.value)}
            onBlur={() => {
              const trimmed = cliPathDraft.trim();
              if (trimmed !== cliPathSetting) {
                void updateSetting("t3_code_cli_path", trimmed);
              }
            }}
            placeholder={t("settings.t3Code.cliPath.placeholder")}
            disabled={isUpdating("t3_code_cli_path")}
            className="min-w-[260px]"
            variant="compact"
          />
        </SettingContainer>

        <SettingContainer
          title={t("settings.t3Code.provider.title")}
          description={t("settings.t3Code.provider.description")}
          descriptionMode="tooltip"
          layout="horizontal"
          grouped={true}
        >
          <Input
            type="text"
            value={providerDraft}
            onChange={(e) => setProviderDraft(e.target.value)}
            onBlur={() => {
              const trimmed = providerDraft.trim();
              if (trimmed !== providerSetting) {
                void updateSetting("t3_code_provider", trimmed);
              }
            }}
            placeholder={t("settings.t3Code.provider.placeholder")}
            disabled={isUpdating("t3_code_provider")}
            className="min-w-[260px]"
            variant="compact"
          />
        </SettingContainer>

        <SettingContainer
          title={t("settings.t3Code.model.title")}
          description={t("settings.t3Code.model.description")}
          descriptionMode="tooltip"
          layout="horizontal"
          grouped={true}
        >
          <Input
            type="text"
            value={modelDraft}
            onChange={(e) => setModelDraft(e.target.value)}
            onBlur={() => {
              const trimmed = modelDraft.trim();
              if (trimmed !== modelSetting) {
                void updateSetting("t3_code_model", trimmed);
              }
            }}
            placeholder={t("settings.t3Code.model.placeholder")}
            disabled={isUpdating("t3_code_model")}
            className="min-w-[260px]"
            variant="compact"
          />
        </SettingContainer>
      </SettingsGroup>
    </div>
  );
};
