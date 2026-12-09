"use client";

import { useRouter } from "next/navigation";
import { PageHeader } from "@/components/patterns/page-header";
import { useAuth } from "./auth-provider";
import { ChangePasswordStep } from "./change-password-step";

/**
 * The console's password-change screen, opened from the navbar user menu at
 * any time, and — since QA LH-ADM-11-03 (ADM-20) — where any page sends a
 * session whose password rotation is still pending (`AuthProvider`).
 *
 * The two cases share one screen but not one form: a pending rotation does
 * not ask for the current password (`POST /api/auth/change-password` does not
 * read it while the flag is set), while a voluntary change must verify it.
 */
export function AccountChangePassword() {
  const router = useRouter();
  const { user } = useAuth();
  const forced = user?.mustChangePassword === true;

  return (
    <div className="flex flex-col gap-6">
      <PageHeader
        // QA LH-ADM-11-03 (ADM-20): the screen the person was sent to says
        // what changes, rather than the generic voluntary-change line. The
        // "why you are here" sentence is the form's own (shared with the
        // full-page step on /login), so it is not written twice.
        title={forced ? "Set a new password" : "Change password"}
        description={
          forced
            ? "Changing it ends every session, and you sign in again with the new one."
            : "Update the password for your account."
        }
      />
      <ChangePasswordStep
        embedded
        forced={forced}
        onDone={() => {
          // Same as the forced flow on /login: `POST
          // /api/auth/change-password` revokes every session for the
          // account, including this one, so the current cookie is dead
          // the instant this succeeds. Send the user to a fresh login
          // rather than back into the (now-unauthenticated) console.
          router.push("/login?passwordChanged=1");
        }}
      />
    </div>
  );
}
