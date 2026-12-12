import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { useBackgroundOperation } from "@/features/instances/context/background-operation-context";
import { useInstanceProcess } from "@/features/instances/hooks/use-instance-process";
import { formatByteSize } from "@/lib/format";
import type { NavmeshStatus } from "@/types";
import { invoke } from "@tauri-apps/api/core";
import { Route } from "lucide-react";
import { useCallback, useEffect, useState } from "react";
import { toast } from "sonner";

const STATE_TEXT: Record<NavmeshStatus["state"], string> = {
  current: "Up to date",
  stale: "Needs a rebuild",
  missing: "Not built",
  unavailable: "Not available",
};

/**
 * The instance's navmesh cache: OpenMW's pathfinding data, built ahead of time by the TES3MP-NG package's
 * openmw-navmeshtool from this player's own mods, so nothing large has to be downloaded.
 */
export function useNavmesh(instanceId: string, instanceName: string) {
  const { runOperation, isRunning } = useBackgroundOperation();
  const [status, setStatus] = useState<NavmeshStatus | null>(null);

  const refresh = useCallback(async () => {
    try {
      const next = await invoke<NavmeshStatus>("get_instance_navmesh_status", {
        instanceId,
      });
      setStatus(next);
      return next;
    } catch {
      setStatus(null);
      return null;
    }
  }, [instanceId]);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  const build = useCallback(async () => {
    try {
      const next = await runOperation({
        instanceId,
        instanceName,
        kind: "buildNavmesh",
        detail: "Building pathfinding data for this modlist…",
        task: (operationId) =>
          invoke<NavmeshStatus>("build_instance_navmesh", {
            instanceId,
            operationId,
          }),
      });
      setStatus(next);
      toast.success("Navmesh built");
    } catch (error) {
      toast.error(`Navmesh build failed: ${error}`);
    }
  }, [instanceId, instanceName, runOperation]);

  /** After an install or sync: builds only when the mods changed since the last build */
  const buildIfNeeded = useCallback(async () => {
    if (isRunning()) return;
    const current = await refresh();
    if (current && (current.state === "missing" || current.state === "stale")) {
      await build();
    }
  }, [build, isRunning, refresh]);

  return { status, refresh, build, buildIfNeeded };
}

export function NavmeshSection({
  instanceId,
  instanceName,
  synced = false,
  navmesh,
}: {
  instanceId: string;
  instanceName: string;
  synced?: boolean;
  navmesh: ReturnType<typeof useNavmesh>;
}) {
  const client = useInstanceProcess(instanceId, "client", synced);
  const { isRunning } = useBackgroundOperation();
  const { status } = navmesh;
  const building = isRunning("buildNavmesh");
  const unavailable = status?.state === "unavailable";

  return (
    <div className="flex flex-col gap-2">
      <div className="flex flex-wrap items-center gap-2">
        <Badge
          variant={status?.state === "current" ? "secondary" : "outline"}
          className="font-display text-[0.7rem] tracking-[0.15em] uppercase"
        >
          {status ? STATE_TEXT[status.state] : "Checking…"}
        </Badge>
        {status?.dbBytes ? (
          <span className="font-mono text-[0.75rem] text-foreground/60">
            {formatByteSize(status.dbBytes)}
          </span>
        ) : null}
        {status?.builtAt ? (
          <span className="font-mono text-[0.75rem] text-foreground/60">
            built {new Date(status.builtAt).toLocaleString()}
          </span>
        ) : null}
      </div>
      <Button
        variant="outline"
        className="h-10 w-full"
        disabled={building || unavailable || client.running || client.launching || isRunning()}
        onClick={() => void navmesh.build()}
      >
        <Route data-icon="inline-start" />
        {building ? "Building navmesh…" : "Build navmesh"}
      </Button>
      <p className="font-serif text-sm leading-relaxed text-foreground/60">
        {unavailable
          ? `This instance's TES3MP-NG package has no openmw-navmeshtool, so ${instanceName}'s NPCs build their paths in game.`
          : client.running
            ? "Stop the client to build: the game uses the navmesh while it runs."
            : "Builds once after installs and syncs, using all CPU cores at low priority. It takes a few minutes and then only updates what your mods change."}
      </p>
    </div>
  );
}
