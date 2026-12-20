import { ModuleGate } from "@/components/module-gate"

/** `ADM-5` D14: `/connectors/upload` shows the switched-off page when `uploads` is off; the core Sources list stays open. */
export default function UploadLayout({ children }: { children: React.ReactNode }) {
  return <ModuleGate module="uploads">{children}</ModuleGate>
}
