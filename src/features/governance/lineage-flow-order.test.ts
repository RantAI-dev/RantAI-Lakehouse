// `DATA-84` (QA `LH-BI-14-02`, `LH-BLD-15-08`): the lineage Graph strip shows
// nodes in data-flow order, following the recorded edges rather than the API's
// alphabetical node order.
import { describe, expect, it } from "bun:test"
import { flowOrderNodes } from "./lineage-graph"

const NODES = [
  // Deliberately the API's id order: BRONZE, CHART, FOCUS(serving), SILVER, UPLOAD.
  { id: "bronze:orders", label: "bronze.orders", kind: "bronze" },
  { id: "chart:c1", label: "Total per customer", kind: "chart" },
  { id: "table:serving.mart", label: "serving.mart", kind: "focus" },
  { id: "table:silver.orders", label: "silver.orders", kind: "silver" },
  { id: "upload:u1", label: "orders.csv", kind: "upload" },
]

describe("flowOrderNodes (DATA-84)", () => {
  it("orders an upload feeding bronze -> silver -> gold -> chart in flow order", () => {
    const graph = {
      focus: "serving.mart",
      nodes: NODES,
      edges: [
        { id: "e1", from: "upload:u1", to: "bronze:orders", kind: "ingest" },
        { id: "e2", from: "bronze:orders", to: "table:silver.orders", kind: "pipeline" },
        { id: "e3", from: "table:silver.orders", to: "table:serving.mart", kind: "view" },
        { id: "e4", from: "table:serving.mart", to: "chart:c1", kind: "chart" },
      ],
      columnMappings: [],
      supported: true,
    }
    expect(flowOrderNodes(graph).map((n) => n.id)).toEqual([
      "upload:u1",
      "bronze:orders",
      "table:silver.orders",
      "table:serving.mart",
      "chart:c1",
    ])
  })

  it("keeps a cycle and focus-only nodes deterministic and draws every node once", () => {
    const graph = {
      focus: "serving.mart",
      nodes: [
        ...NODES,
        { id: "table:silver.loop_a", label: "silver.loop_a", kind: "silver" },
        { id: "table:silver.loop_b", label: "silver.loop_b", kind: "silver" },
        { id: "metric:m1", label: "Metric only", kind: "metric" },
      ],
      edges: [
        { id: "e1", from: "table:silver.loop_a", to: "table:silver.loop_b", kind: "view" },
        { id: "e2", from: "table:silver.loop_b", to: "table:silver.loop_a", kind: "view" },
      ],
      columnMappings: [],
      supported: true,
    }
    const first = flowOrderNodes(graph).map((n) => n.id)
    const second = flowOrderNodes(graph).map((n) => n.id)
    expect(first).toEqual(second)
    expect(new Set(first).size).toBe(graph.nodes.length)
    expect(first.sort()).toEqual(graph.nodes.map((n) => n.id).sort())
  })
})
