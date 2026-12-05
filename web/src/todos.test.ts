import { describe, expect, test } from "bun:test";
import {
  TodoClientStore,
  fuzzyMatchIndices,
  todoGroupProgress,
  todoStorageKey,
  todoSummary,
  type TodoList,
} from "./todos";

const sampleList: TodoList = {
  list: { pane: 7 },
  groups: [
    {
      title: "Build",
      items: [
        { id: 1, text: "Wire protocol", status: "done" },
        { id: 2, text: "Build web drawer", status: "active" },
        { id: 3, text: "Run tests", status: "pending" },
      ],
    },
    {
      title: "Override",
      progress: 0.8,
      items: [{ id: 4, text: "Ship", status: "pending" }],
    },
  ],
  next_id: 5,
  rev: 2,
  updated_at_ms: 1700000000000,
};

describe("todos", () => {
  test("computes group and list summaries", () => {
    expect(todoGroupProgress(sampleList.groups[0])).toBeCloseTo(0.5, 4);
    expect(todoGroupProgress(sampleList.groups[1])).toBeCloseTo(0.8, 4);
    const s = todoSummary(sampleList);
    expect(s).toEqual({
      done: 1,
      active: 1,
      total: 4,
      progress: 1.5 / 4,
      activeText: "Build web drawer",
    });
  });

  test("fuzzy matches with smart case and multi-term order independence", () => {
    const m = fuzzyMatchIndices("web bld", "Build web drawer");
    expect(m).not.toBeNull();
    expect(m!.size).toBe(6);

    expect(fuzzyMatchIndices("Build", "Build web drawer")).not.toBeNull();
    expect(fuzzyMatchIndices("Build", "build web drawer")).toBeNull();
    expect(fuzzyMatchIndices("zzz", "Build web drawer")).toBeNull();
  });

  test("store tracks pane and named lists across updates and clears", () => {
    const store = new TodoClientStore();
    store.setAll([sampleList]);
    expect(todoStorageKey({ pane: 7 })).toBe("pane:7");
    expect(store.summaryForPanes([3, 7])?.total).toBe(4);

    const named: TodoList = {
      ...sampleList,
      list: { named: "sprint" },
    };
    store.applyChanged(named.list, named);
    expect(store.namedLists().map((l) => l.list)).toEqual([{ named: "sprint" }]);

    store.applyChanged({ pane: 7 }, null);
    expect(store.summaryForPanes([7])).toBeNull();
  });

  test("store ignores stale rev updates", () => {
    const store = new TodoClientStore();
    const newer: TodoList = { ...sampleList, rev: 5 };
    const stale: TodoList = { ...sampleList, rev: 4, groups: [{ title: "Old", items: [] }] };
    store.applyChanged(newer.list, newer);
    store.applyChanged(stale.list, stale);
    expect(store.get(newer.list)?.rev).toBe(5);
    expect(store.get(newer.list)?.groups[0].title).toBe("Build");
  });
});
