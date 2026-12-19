"use client";

import * as React from "react";
import { useSearchParams } from "next/navigation";
import { TriangleAlert } from "lucide-react";

/**
 * The query parameter the API's OIDC callback uses to tell the console
 * that this sign-in succeeded with a caveat (`SEC-39`). It rides on the
 * redirect to the flow cookie's `next` path, so the notice appears on the
 * page the user actually lands on after signing in — the console has no
 * separate "callback result" screen.
 */
export const SSO_NOTICE_PARAM = "ssoNotice";

/**
 * The fixed notice for each code. Only codes listed here are rendered;
 * anything else (an older console, a hand-typed URL) shows nothing. The
 * API sends the code, never the sentence, so the wording lives in one
 * place.
 *
 * `group_overage`: Entra ID replaces the `groups` claim with an overage
 * marker when a user belongs to more groups than fit in the token, so no
 * group-based role could be applied (`docs/OPERATIONS.md`, Microsoft Entra
 * ID → Limits). Following Microsoft Graph to fetch the list is the full
 * fix and is not built.
 */
const NOTICES: Record<string, string> = {
  group_overage:
    "Your account is in more groups than the sign-in token can list, so no group-based role was applied. Ask an administrator to assign your role directly or to limit the groups sent in the token.",
  // `SEC-65` D2: the provider did not confirm the address, so the sign-in
  // was not joined to the existing account. The API sends this code on the
  // redirect to the sign-in page; the sentence is the same whether the
  // account is active or not.
  email_not_verified:
    "Your identity provider did not confirm your email address, so this sign-in cannot be joined to your existing account. Ask an administrator.",
  // `ADM-21` (`LH-ADM-12-03`, `LH-ADM-16-03`) / `ADM-28`: every other refusal
  // in the callback — a stale, replayed or forged callback, a cancelled
  // sign-in, an account that is switched off or not linked — lands here. The
  // API deliberately sends one code for all of them, so this fixed honest
  // sentence names the possible causes without saying which check refused
  // this attempt, and carries no secret or provider text.
  sso_refused:
    "Single sign-on could not sign you in. Your account may be inactive or not linked to this sign-in provider, or the sign-in link expired or was already used. Try again from this page, and ask an administrator if it keeps happening.",
};

/**
 * A one-line notice for a sign-in that succeeded with a caveat (`SEC-39`),
 * or that was refused because the provider did not confirm the email
 * (`SEC-65` D2). Renders nothing otherwise, so it is safe to mount on every
 * page.
 *
 * Mounted in two places: under the navbar for the whole authenticated
 * console (`AppFrame`), and on the sign-in page (`LoginPage`) — the latter
 * is where `SEC-65`'s refusal redirect lands.
 *
 * Must be rendered under a `<Suspense>` boundary: it reads
 * `useSearchParams()`, which Next.js requires to be wrapped for pages it
 * prerenders (see `AppFrame`).
 */
export function SsoNotice() {
  const params = useSearchParams();
  const code = params.get(SSO_NOTICE_PARAM);
  // Own keys only: a hand-typed `?ssoNotice=toString` must not reach
  // `Object.prototype` (PR review, `SEC-39`).
  const text = code && Object.hasOwn(NOTICES, code) ? NOTICES[code] : undefined;
  if (!text) return null;

  return (
    <p
      role="status"
      className="mb-4 flex items-start gap-2 rounded-lg bg-amber-500/10 px-3.5 py-2.5 text-sm text-amber-700 dark:text-amber-400"
    >
      <TriangleAlert className="mt-0.5 size-4 shrink-0" aria-hidden />
      <span>{text}</span>
    </p>
  );
}
