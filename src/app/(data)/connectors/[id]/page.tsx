"use client"

import { useParams } from "next/navigation"
import { useAuth } from "@/features/auth/auth-provider"
import { ConnectorDetailPage } from "@/features/connectors/connector-detail-page"

/** Thin App Router page for ConnectorDetailPage. */
export default function Page() {
  const params = useParams<{ id: string }>()
  // `ADM-5` D14: an existing connector of a switched-off type stays listed
  // and readable, marked "Switched off", with Run now disabled.
  const { disabledConnectorTypes } = useAuth()
  return <ConnectorDetailPage connectorId={params.id} disabledConnectorTypes={disabledConnectorTypes} />
}
