"use client"

import * as React from "react"
import { SelectField } from "@/components/patterns/select-field"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import type { CdcMongoDial } from "@/services/contracts/connectors"
import { DEFAULT_CDC_SSL_MODE } from "./cdc-dial-form"
import { CDC_SSL_MODES } from "./ssl-modes"

/**
 * The change-capture modes, with `require` worded as MongoDB treats it (`SRC-57`): its driver checks the certificate
 * in every TLS mode and `require` leaves only the host name out (`render_mongodb_connect_config`,
 * `lakehouse-store/src/cdc.rs`), so the SQL form's "certificate not checked" would be false here.
 */
const MONGO_SSL_MODES = CDC_SSL_MODES.map((mode) =>
  mode.value === "require" ? { ...mode, label: "Require (encrypted, host name not checked)" } : mode
)

/**
 * `dial` for a MongoDB change-capture connector (`SRC-4` slice 5, decision S5-i): the `cdc` adapter
 * with `driver: "mongodb"`. It is its own form beside `CdcDialForm` because the dial has another
 * shape: one `host:port` instead of a host and a port, and a required replica set name
 * instead of a slot, a publication or a server id.
 *
 * Nothing is pre-filled with an invented value: the replica set starts empty (change streams need a
 * replica set, and only the server's own configuration knows its name), and `Dial::parse` already
 * rejects a missing value on every `PUT` with its own fixed sentence, so this form adds no
 * client-side required-field rule that could drift from it. The password is not in this form: it is
 * the credential field every connector has. The TLS mode is always sent, `require` unless a person
 * chose another (`SRC-57`), as `CdcDialForm` does.
 */
export function CdcMongoDialForm({
  value,
  onChange,
}: {
  value: CdcMongoDial | null
  onChange: (next: CdcMongoDial) => void
}) {
  const dial: CdcMongoDial = value ?? {
    driver: "mongodb",
    hosts: [""],
    database: "",
    user: "",
    replicaSet: "",
    sslMode: DEFAULT_CDC_SSL_MODE,
  }
  function set<K extends keyof CdcMongoDial>(key: K, v: CdcMongoDial[K]) {
    const next = { ...dial, [key]: v }
    onChange({ ...next, sslMode: next.sslMode || DEFAULT_CDC_SSL_MODE })
  }
  // One host (`SRC-4` slice 5 review BLOCKER 1): the API refuses any other count. The contract keeps
  // `hosts` a list so the shape can grow with a bounded check later; this form edits its first entry.
  return (
    <div className="grid gap-3">
      <div className="space-y-1.5">
        <Label htmlFor="cdc-mongo-dial-host">Host (host:port)</Label>
        <Input
          id="cdc-mongo-dial-host"
          value={dial.hosts[0] ?? ""}
          onChange={(e) => set("hosts", [e.target.value])}
          placeholder="mongo-0.internal.example.com:27017"
          autoComplete="off"
        />
        <p className="text-xs text-muted-foreground">
          One member of the replica set that change streams can be read from.
        </p>
      </div>
      <div className="space-y-1.5">
        <Label htmlFor="cdc-mongo-dial-replica-set">Replica set name</Label>
        <Input
          id="cdc-mongo-dial-replica-set"
          value={dial.replicaSet}
          onChange={(e) => set("replicaSet", e.target.value)}
          autoComplete="off"
        />
        <p className="text-xs text-muted-foreground">The name in the server&apos;s replica set configuration.</p>
      </div>
      <div className="grid gap-3 sm:grid-cols-2">
        <div className="space-y-1.5">
          <Label htmlFor="cdc-mongo-dial-database">Database</Label>
          <Input
            id="cdc-mongo-dial-database"
            value={dial.database}
            onChange={(e) => set("database", e.target.value)}
            placeholder="sales"
            autoComplete="off"
          />
        </div>
        <div className="space-y-1.5">
          <Label htmlFor="cdc-mongo-dial-user">User</Label>
          <Input
            id="cdc-mongo-dial-user"
            value={dial.user}
            onChange={(e) => set("user", e.target.value)}
            placeholder="lakehouse_cdc"
            autoComplete="off"
          />
        </div>
      </div>
      <div className="space-y-1.5">
        <Label htmlFor="cdc-mongo-dial-ssl-mode">TLS mode</Label>
        {/* A stored mode this list does not have is kept last and shown as it is. */}
        <SelectField
          id="cdc-mongo-dial-ssl-mode"
          className="w-full"
          value={dial.sslMode || DEFAULT_CDC_SSL_MODE}
          options={[
            ...MONGO_SSL_MODES,
            ...(dial.sslMode && !MONGO_SSL_MODES.some((m) => m.value === dial.sslMode)
              ? [{ value: dial.sslMode, label: dial.sslMode }]
              : []),
          ]}
          onValueChange={(next) => set("sslMode", next)}
        />
        <p className="text-xs text-muted-foreground">
          Every TLS mode checks the certificate against the capture worker&apos;s trust store.
        </p>
      </div>
    </div>
  )
}
