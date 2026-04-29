import React, { useEffect, useState, useCallback } from "react";
import { useTranslation } from "react-i18next";
import { SettingContainer } from "../../ui/SettingContainer";
import { commands, MetricsSnapshot } from "@/bindings";

interface MetricsPanelProps {
  descriptionMode?: "tooltip" | "inline";
  grouped?: boolean;
}

const REFRESH_MS = 2000;

export const MetricsPanel: React.FC<MetricsPanelProps> = ({
  descriptionMode = "inline",
  grouped = false,
}) => {
  const { t } = useTranslation();
  const [snap, setSnap] = useState<MetricsSnapshot | null>(null);

  const refresh = useCallback(async () => {
    try {
      const result = await commands.getMetricsSnapshot();
      setSnap(result);
    } catch {
      // Telemetry must never crash the UI — drop snapshots on error.
    }
  }, []);

  useEffect(() => {
    refresh();
    const id = window.setInterval(refresh, REFRESH_MS);
    return () => window.clearInterval(id);
  }, [refresh]);

  const total = (ok: number, err: number) => ok + err;
  const successRate = (ok: number, err: number) => {
    const sum = total(ok, err);
    return sum === 0 ? "—" : `${((ok / sum) * 100).toFixed(1)}%`;
  };

  return (
    <SettingContainer
      title={t("settings.debug.metrics.title")}
      description={t("settings.debug.metrics.description")}
      descriptionMode={descriptionMode}
      grouped={grouped}
      layout="stacked"
    >
      {snap === null ? (
        <div className="text-sm text-gray-500">
          {t("settings.debug.metrics.loading")}
        </div>
      ) : (
        <div className="grid grid-cols-2 gap-3 text-sm">
          <MetricCell
            label={t("settings.debug.metrics.transcribeSuccessRate")}
            value={successRate(snap.transcribe_ok, snap.transcribe_err)}
            sub={`${snap.transcribe_ok}/${total(
              snap.transcribe_ok,
              snap.transcribe_err,
            )}`}
          />
          <MetricCell
            label={t("settings.debug.metrics.pasteSuccessRate")}
            value={successRate(snap.paste_ok, snap.paste_err)}
            sub={`${snap.paste_ok}/${total(snap.paste_ok, snap.paste_err)}`}
          />
          <MetricCell
            label={t("settings.debug.metrics.transcribeP50")}
            value={`${snap.transcribe_p50_ms} ms`}
            sub={`p95 ${snap.transcribe_p95_ms} ms`}
          />
          <MetricCell
            label={t("settings.debug.metrics.pasteP50")}
            value={`${snap.paste_p50_ms} ms`}
            sub={`p95 ${snap.paste_p95_ms} ms`}
          />
        </div>
      )}
    </SettingContainer>
  );
};

const MetricCell: React.FC<{ label: string; value: string; sub: string }> = ({
  label,
  value,
  sub,
}) => (
  <div className="rounded-md border border-gray-200 dark:border-gray-700 px-3 py-2">
    <div className="text-xs text-gray-500 dark:text-gray-400">{label}</div>
    <div className="text-base font-mono font-semibold">{value}</div>
    <div className="text-xs text-gray-500 dark:text-gray-400 font-mono">
      {sub}
    </div>
  </div>
);
