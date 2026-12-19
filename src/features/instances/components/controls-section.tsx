import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
  AlertDialogTrigger,
} from "@/components/ui/alert-dialog";
import { Button } from "@/components/ui/button";
import { Label } from "@/components/ui/label";
import { Switch } from "@/components/ui/switch";
import { useInstanceProcess } from "@/features/instances/hooks/use-instance-process";
import type { InstanceSettings } from "@/types";
import { invoke } from "@tauri-apps/api/core";
import { Keyboard } from "lucide-react";
import { useEffect, useState } from "react";
import { toast } from "sonner";

/** Host side: whether players start with this instance's key bindings and mod settings. */
export function ShareControlsSection({ instanceId }: { instanceId: string }) {
  const [shared, setShared] = useState<boolean | null>(null);
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    let active = true;
    invoke<InstanceSettings>("get_instance_settings", { instanceId })
      .then((settings) => active && setShared(settings.shareControls))
      .catch((error) => toast.error(String(error)));
    return () => {
      active = false;
    };
  }, [instanceId]);

  const change = async (shareControls: boolean) => {
    setSaving(true);
    try {
      // Read again, so settings saved on another page since then are kept
      const settings = await invoke<InstanceSettings>("get_instance_settings", {
        instanceId,
      });
      const saved = await invoke<InstanceSettings>(
        "save_instance_settings_command",
        { instanceId, settings: { ...settings, shareControls } },
      );
      setShared(saved.shareControls);
    } catch (error) {
      toast.error(String(error));
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="flex items-start gap-3">
      <Switch
        id={`share-controls-${instanceId}`}
        checked={shared ?? false}
        disabled={shared === null || saving}
        onCheckedChange={(checked) => void change(checked)}
      />
      <div className="space-y-1">
        <Label htmlFor={`share-controls-${instanceId}`}>
          Share my controls as players' defaults
        </Label>
        <p className="font-serif text-sm leading-relaxed text-foreground/60">
          Shares your game keys and all your mods' player settings, which hold
          their hotkeys. Set them in game, close the client, then save the
          manifest again to share the changes.
        </p>
      </div>
    </div>
  );
}

/** Player side: go back to the host's key bindings and mod settings. */
export function ResetControlsSection({
  instanceId,
  syncBusy,
}: {
  instanceId: string;
  syncBusy: boolean;
}) {
  const client = useInstanceProcess(instanceId, "client", true);
  const [resetting, setResetting] = useState(false);

  const reset = async () => {
    setResetting(true);
    try {
      await invoke("reset_instance_controls", { instanceId });
      toast.success("Controls reset to the host's");
    } catch (error) {
      toast.error(String(error));
    } finally {
      setResetting(false);
    }
  };

  return (
    <div className="flex flex-col gap-2">
      <AlertDialog>
        <AlertDialogTrigger asChild>
          <Button
            variant="outline"
            className="h-10 w-full"
            disabled={
              resetting || syncBusy || client.running || client.launching
            }
          >
            <Keyboard data-icon="inline-start" />
            {resetting ? "Resetting…" : "Reset controls to the host's"}
          </Button>
        </AlertDialogTrigger>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>Reset controls to the host's?</AlertDialogTitle>
            <AlertDialogDescription>
              This replaces your key bindings and all your mods' player
              settings, not only their hotkeys, with the host's from your last
              sync. Your current files are backed up in this instance's
              tes3mp/config folder.
            </AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>Cancel</AlertDialogCancel>
            <AlertDialogAction onClick={() => void reset()}>
              Reset controls
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
      <p className="font-serif text-sm leading-relaxed text-foreground/60">
        {client.running
          ? "Stop the client to reset: the game saves its controls when it closes."
          : "Your first sync starts you with the host's controls. After that they're yours, and syncs don't change them."}
      </p>
    </div>
  );
}
