import { beforeEach, describe, expect, test } from "bun:test";
import type { HostRecord } from "./models";
import { buildHostTableTree, hostGroupKey } from "./host-organization";
import {
  collectExpandableHostGroupKeys,
  HOST_LIST_EXPANDED_GROUPS_STORAGE_KEY,
  persistExpandedHostGroupKeys,
  readExpandedHostGroupKeys,
  resolveExpandedHostGroupKeys,
} from "./host-list-expansion";

function host(id: string, group?: string): HostRecord {
  return {
    id,
    name: id,
    address: `${id}.example.com`,
    port: 22,
    username: "root",
    authMethod: "password",
    connectTimeoutSeconds: 10,
    keepAliveIntervalSeconds: 15,
    autoReconnect: true,
    maxReconnectAttempts: 3,
    group,
  };
}

describe("host list expansion state", () => {
  beforeEach(() => {
    window.localStorage.removeItem(HOST_LIST_EXPANDED_GROUPS_STORAGE_KEY);
  });

  test("collects expandable group keys in tree order", () => {
    const rows = buildHostTableTree([
      host("east", "生产/华东"),
      host("prod", "生产"),
      host("test", "测试"),
      host("local"),
    ]);

    expect(collectExpandableHostGroupKeys(rows)).toEqual([
      hostGroupKey("测试"),
      hostGroupKey("生产"),
      hostGroupKey("生产/华东"),
    ]);
  });

  test("defaults to fully collapsed when nothing is recorded", () => {
    expect(readExpandedHostGroupKeys()).toEqual([]);

    window.localStorage.setItem(HOST_LIST_EXPANDED_GROUPS_STORAGE_KEY, "{");
    expect(readExpandedHostGroupKeys()).toEqual([]);
  });

  test("ignores malformed recorded values", () => {
    window.localStorage.setItem(
      HOST_LIST_EXPANDED_GROUPS_STORAGE_KEY,
      JSON.stringify({ keys: [hostGroupKey("测试")] }),
    );
    expect(readExpandedHostGroupKeys()).toEqual([]);
  });

  test("persists the latest expanded groups and sanitizes entries", () => {
    persistExpandedHostGroupKeys([
      hostGroupKey("测试"),
      hostGroupKey("测试"),
      "",
      1 as unknown as string,
    ]);
    expect(readExpandedHostGroupKeys()).toEqual([hostGroupKey("测试")]);

    persistExpandedHostGroupKeys([]);
    expect(readExpandedHostGroupKeys()).toEqual([]);

    persistExpandedHostGroupKeys([hostGroupKey("生产")]);
    expect(readExpandedHostGroupKeys()).toEqual([hostGroupKey("生产")]);
  });

  test("keeps only groups that still exist", () => {
    expect(
      resolveExpandedHostGroupKeys(
        [
          hostGroupKey("测试"),
          hostGroupKey("生产"),
          hostGroupKey("生产"),
          hostGroupKey("已删除"),
        ],
        [hostGroupKey("生产"), hostGroupKey("新增")],
      ),
    ).toEqual([hostGroupKey("生产")]);
  });

  test("degrades safely when storage is unavailable", () => {
    expect(
      readExpandedHostGroupKeys({
        getItem: () => {
          throw new Error("denied");
        },
      }),
    ).toEqual([]);
    expect(() =>
      persistExpandedHostGroupKeys([hostGroupKey("测试")], {
        setItem: () => {
          throw new Error("denied");
        },
      }),
    ).not.toThrow();
  });
});
