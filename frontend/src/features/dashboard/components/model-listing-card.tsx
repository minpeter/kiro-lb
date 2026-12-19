import { useCallback, useEffect, useRef, useState } from "react";
import { ListChecks, RefreshCw } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { dashboardApi } from "../api";
import { pushError } from "../alerts";
import { compareModels } from "../model-family";
import { usePreferences } from "../preferences";
import type { DashboardModel } from "../types";
import { ModelMark } from "./model-marks";

export function ModelListingCard({ onNotice }: { onNotice: (message: string) => void }) {
  const { t } = usePreferences();
  const [models, setModels] = useState<DashboardModel[]>([]);
  const [hidden, setHidden] = useState<string[]>([]);
  const [busy, setBusy] = useState<"load" | "save" | "refresh" | null>("load");
  // Monotonic generation so a slow initial load cannot overwrite a newer
  // refresh or toggle result, plus a synchronous ref to block overlapping clicks.
  const loadIdRef = useRef(0);
  const busyRef = useRef(false);

  const load = useCallback(async () => {
    const id = ++loadIdRef.current;
    try {
      const data = await dashboardApi.dashboardModels();
      if (id !== loadIdRef.current) return;
      setModels([...data.models].sort((a, b) => compareModels(a.id, b.id)));
      setHidden(data.hidden ?? []);
    } catch (e) {
      if (id === loadIdRef.current) pushError(e);
    } finally {
      if (id === loadIdRef.current) {
        setBusy((current) => (current === "load" ? null : current));
      }
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const toggle = async (model: DashboardModel, listed: boolean) => {
    if (busyRef.current) return;
    const id = model.id;
    const key = model.key ?? id;
    const next = listed ? hidden.filter((h) => h !== key) : [...hidden.filter((h) => h !== key), key];
    loadIdRef.current += 1;
    busyRef.current = true;
    setBusy("save");
    try {
      const saved = await dashboardApi.saveListedModels(next);
      setHidden(saved.hidden);
      setModels((current) => current.map((m) => (m.id === id ? { ...m, listed } : m)));
    } catch (e) {
      pushError(e);
    } finally {
      busyRef.current = false;
      setBusy(null);
    }
  };

  const refresh = async () => {
    if (busyRef.current) return;
    loadIdRef.current += 1;
    busyRef.current = true;
    setBusy("refresh");
    try {
      const result = await dashboardApi.refreshModels();
      onNotice(t("settings.modelsRefreshed", { accounts: result.refreshed, models: result.models }));
      await load();
    } catch (e) {
      pushError(e);
    } finally {
      busyRef.current = false;
      setBusy(null);
    }
  };

  return (
    <Card>
      <CardHeader>
        <CardTitle className="flex items-center gap-2">
          <ListChecks size={16} aria-hidden /> {t("settings.listingTitle")}
        </CardTitle>
        <CardDescription>{t("settings.listingDescription")}</CardDescription>
      </CardHeader>
      <CardContent className="space-y-3">
        <div className="grid gap-2 sm:grid-cols-2 lg:grid-cols-3">
          {models.map((m) => {
            const listed = m.listed ?? !hidden.includes(m.key ?? m.id);
            return (
              <label key={m.id} className="flex items-center gap-2 text-sm">
                <input
                  type="checkbox"
                  checked={listed}
                  disabled={busy !== null}
                  onChange={(event) => void toggle(m, event.target.checked)}
                />
                <ModelMark model={m.id} />
                <span className="font-mono text-xs">{m.listedAs ?? m.id}</span>
              </label>
            );
          })}
        </div>
        <Button variant="secondary" onClick={() => void refresh()} disabled={busy !== null}>
          <RefreshCw size={14} aria-hidden className={busy === "refresh" ? "animate-spin" : undefined} />
          {t("settings.refreshModels")}
        </Button>
      </CardContent>
    </Card>
  );
}
