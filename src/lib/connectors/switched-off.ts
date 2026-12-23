import type { Connector } from "@/services/contracts/connectors"

/** The badge and tooltip words for a connector whose type is switched off (`ADM-5` D12, `ADM-5-AC8`). */
export const SWITCHED_OFF_LABEL = "Switched off"
export const SWITCHED_OFF_TITLE = "This connector type is switched off on this installation."
export const SWITCHED_OFF_RUN_REASON =
  "This connector type is switched off on this installation, so it cannot be run."

/**
 * Whether an existing connector's type is switched off (`ADM-5` D12/D14).
 * The API's `switchedOff` flag is authoritative; the session's
 * `disabledConnectorTypes` list is the belt-and-suspenders fallback so an
 * older API answer still marks the row, and the UI can never offer Run now
 * for a type the installation turned off.
 */
export function isConnectorSwitchedOff(
  connector: Pick<Connector, "type"> & { switchedOff?: boolean },
  disabledConnectorTypes: readonly string[] = [],
): boolean {
  return connector.switchedOff === true || disabledConnectorTypes.includes(connector.type)
}
