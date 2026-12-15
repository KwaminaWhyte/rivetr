import { useRef, useState } from "react";
import { useMutation } from "@tanstack/react-query";
import { Check, Copy } from "lucide-react";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { api } from "@/lib/api";
import { copyText } from "@/lib/clipboard";
import type { TeamMemberWithUser } from "@/types/api";

interface ResetPasswordDialogProps {
  teamId: string;
  member: TeamMemberWithUser;
  onClose: () => void;
}

/**
 * Creates a single-use reset link for a member and shows it once. Mount it per
 * member, so a link never outlives the dialog it was created in.
 */
export function ResetPasswordDialog({ teamId, member, onClose }: ResetPasswordDialogProps) {
  const linkRowRef = useRef<HTMLDivElement>(null);
  const [copied, setCopied] = useState(false);

  const resetMutation = useMutation({
    mutationFn: () => api.resetMemberPassword(teamId, member.user_id),
    onError: (error) => {
      toast.error(error instanceof Error ? error.message : "Failed to create the reset link");
    },
  });
  const reset = resetMutation.data;
  // This browser's origin works even when the server has no public URL configured.
  const link = reset ? `${window.location.origin}${reset.reset_path}` : "";

  const handleCopy = async () => {
    if (await copyText(link, linkRowRef.current ?? undefined)) {
      setCopied(true);
      setTimeout(() => setCopied(false), 2000);
    } else {
      toast.error("Could not copy the link. Select it and copy it by hand.");
    }
  };

  return (
    <Dialog open onOpenChange={(open) => !open && onClose()}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>Reset password</DialogTitle>
          <DialogDescription>
            {reset
              ? reset.email_sent
                ? `The link was emailed to ${member.user_email}. You can also send it yourself.`
                : `The link was not emailed. Send it to ${member.user_name} privately.`
              : `Create a single-use link for ${member.user_name} (${member.user_email}) to choose a new password. Their current password works until they use it.`}
          </DialogDescription>
        </DialogHeader>

        {reset && (
          <div className="space-y-2">
            <Label htmlFor="reset-link">Reset link</Label>
            <div ref={linkRowRef} className="flex gap-2">
              <Input
                id="reset-link"
                readOnly
                value={link}
                onFocus={(e) => e.currentTarget.select()}
                className="font-mono text-xs"
              />
              <Button type="button" variant="outline" onClick={handleCopy}>
                {copied ? <Check className="h-4 w-4" /> : <Copy className="h-4 w-4" />}
                {copied ? "Copied" : "Copy"}
              </Button>
            </div>
            <p className="text-xs text-muted-foreground">
              Expires at {new Date(reset.expires_at).toLocaleTimeString()}. Anyone with this link
              can set the password. It is not shown again.
            </p>
          </div>
        )}

        <DialogFooter>
          {reset ? (
            <Button onClick={onClose}>Done</Button>
          ) : (
            <>
              <Button variant="outline" onClick={onClose}>
                Cancel
              </Button>
              <Button onClick={() => resetMutation.mutate()} disabled={resetMutation.isPending}>
                {resetMutation.isPending ? "Creating..." : "Create reset link"}
              </Button>
            </>
          )}
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
