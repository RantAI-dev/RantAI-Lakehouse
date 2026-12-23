"use client"

import * as React from "react"
import {
  CalendarClockIcon,
  GaugeIcon,
  HistoryIcon,
  LogInIcon,
  MailIcon,
  MapIcon,
  RocketIcon,
  BotIcon,
  SettingsIcon,
  TagsIcon,
} from "lucide-react"
import { ModuleGate } from "@/components/module-gate"
import { LineTabsList, type LineTab } from "@/components/patterns/line-tabs"
import { PageHeader } from "@/components/patterns/page-header"
import { Tabs, TabsContent } from "@/components/ui/tabs"
import { useUrlTab } from "@/hooks/use-url-tab"
import { useAuth } from "@/features/auth/auth-provider"
import { TagKeysPage } from "@/features/governance/tag-keys-page"
import { AssistantSettings } from "./assistant-settings"
import { DeploymentSettings } from "./deployment-settings"
import { EmailSettings } from "./email-settings"
import { GeneralSettings } from "./general-settings"
import { MapsPage } from "./maps-page"
import { QueryLimitsSettings } from "./query-limits-settings"
import { RememberedResultsSettings } from "./remembered-results-settings"
import { ReportingSettingsPage } from "./reporting-settings-page"
import { SignInSettings } from "./sign-in-settings"
import { SsoPage } from "./sso-page"

export const SETTINGS_SECTIONS = [
  "reporting",
  "remembered-results",
  "query-limits",
  "sign-in",
  "tag-keys",
  "maps",
] as const
export type SettingsSection = (typeof SETTINGS_SECTIONS)[number]

/**
 * The sections only a holder of `settings:write` sees (`ADM-2`, `ADM-6`,
 * `ADM-7`, `ADM-9`): the workspace's own name and pictures, the deployment's
 * own settings — the mail server, the account, the console's address, the
 * assistant's provider — which are not every signed-in person's business.
 */
export const ADMIN_SETTINGS_SECTIONS = ["general", "deployment", "email", "assistant"] as const
export type AdminSettingsSection = (typeof ADMIN_SETTINGS_SECTIONS)[number]

/** Every section of the page, administrator's or not. */
export type AnySettingsSection = SettingsSection | AdminSettingsSection

const TABS: LineTab[] = [
  { value: "reporting", label: "Reporting", icon: CalendarClockIcon },
  { value: "remembered-results", label: "Remembered results", icon: HistoryIcon },
  { value: "query-limits", label: "Query limits", icon: GaugeIcon },
  { value: "sign-in", label: "Sign-in", icon: LogInIcon },
  { value: "tag-keys", label: "Tag keys", icon: TagsIcon },
  { value: "maps", label: "Maps", icon: MapIcon },
]

const ADMIN_TABS: LineTab[] = [
  // `ADM-2` decision 1: the workspace's own section comes first.
  { value: "general", label: "General", icon: SettingsIcon },
  { value: "deployment", label: "Deployment", icon: RocketIcon },
  { value: "email", label: "Email", icon: MailIcon },
  { value: "assistant", label: "Assistant", icon: BotIcon },
]

/**
 * The sections of an administrator, in the order the strip shows them: the
 * workspace's own and the deployment's own first (`ADM-2`, `ADM-6`, `ADM-7`),
 * then everybody's.
 */
const ADMIN_SECTIONS: readonly AnySettingsSection[] = [
  ...ADMIN_SETTINGS_SECTIONS,
  ...SETTINGS_SECTIONS,
]

/**
 * Settings, one section at a time (`WEB-3` S3-D6). The sections were one
 * long page (reporting, remembered results, query limits, sign-in) plus
 * two pages of their own (Tag keys under Governance, Maps under
 * Administration); each is now a tab here, and the open one is in
 * `?section=` so `/governance/tag-keys` and `/admin/maps` can redirect to
 * theirs. Every section, not the whole page, loads when it is opened.
 *
 * The General, Deployment and Email sections (`ADM-2`, `ADM-6`, `ADM-7`) are
 * only there for a holder of `settings:write`: they name the workspace's own
 * settings and the deployment's own.
 */
export function SettingsPage() {
  const { hasPermission, disabledModules, disabledConnectorTypes } = useAuth()
  const canAdminister = hasPermission("settings:write")
  const sections = canAdminister ? ADMIN_SECTIONS : SETTINGS_SECTIONS
  const tabs = canAdminister ? [...ADMIN_TABS, ...TABS] : TABS
  const [section, setSection] = useUrlTab<AnySettingsSection>("section", sections)
  return (
    <div className="flex flex-col gap-4">
      <PageHeader
        title="Settings"
        description="General: the workspace's own name and logo. Then how this deployment works for everyone: dates and reports, remembered results, query limits, sign-in, tag keys and maps."
      />
      <Tabs
        value={section}
        onValueChange={(v) => setSection(v as AnySettingsSection)}
        className="gap-4"
      >
        <LineTabsList tabs={tabs} active={section} />
        {canAdminister ? (
          <TabsContent value="general">
            <GeneralSettings />
          </TabsContent>
        ) : null}
        {canAdminister ? (
          <TabsContent value="deployment">
            <DeploymentSettings
              onOpenEmail={() => setSection("email")}
              onOpenAssistant={() => setSection("assistant")}
              disabledModules={disabledModules}
              disabledConnectorTypes={disabledConnectorTypes}
            />
          </TabsContent>
        ) : null}
        {canAdminister ? (
          <TabsContent value="email">
            <EmailSettings />
          </TabsContent>
        ) : null}
        {canAdminister ? (
          <TabsContent value="assistant">
            <AssistantSettings />
          </TabsContent>
        ) : null}
        <TabsContent value="reporting">
          <ReportingSettingsPage />
        </TabsContent>
        <TabsContent value="remembered-results">
          <RememberedResultsSettings />
        </TabsContent>
        <TabsContent value="query-limits">
          <QueryLimitsSettings />
        </TabsContent>
        <TabsContent value="sign-in">
          {/* `ADM-8`: the SSO status stays on top, and the deployment's own
              sign-in limits are below it — for a holder of `settings:write`,
              because the server refuses the read to anybody else. */}
          <div className="flex flex-col gap-6">
            <SsoPage />
            {canAdminister ? <SignInSettings /> : null}
          </div>
        </TabsContent>
        <TabsContent value="tag-keys">
          <TagKeysPage />
        </TabsContent>
        <TabsContent value="maps">
          {/* `ADM-5` D2/D14: maps are part of the dashboards module; the tab
              stays in the strip, and its content says switched off when the
              module is off instead of calling a refused `/api/maps`. */}
          <ModuleGate module="dashboards">
            <MapsPage />
          </ModuleGate>
        </TabsContent>
      </Tabs>
    </div>
  )
}
