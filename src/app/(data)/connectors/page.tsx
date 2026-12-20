"use client"

import { useAuth } from "@/features/auth/auth-provider"
import { ConnectorsPage } from "@/features/connectors/connectors-page"

/** Thin App Router page for ConnectorsPage. */
export default function Page() {
  // `ADM-5` D14: the auth context carries the installation's switched-off
  // connector types and whether the uploads module is off.
  const { disabledConnectorTypes, isModuleDisabled } = useAuth()
  return (
    <ConnectorsPage
      disabledConnectorTypes={disabledConnectorTypes}
      uploadsDisabled={isModuleDisabled("uploads")}
    />
  )
}
