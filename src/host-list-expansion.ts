import type { HostTableRow } from "./host-organization";

export const HOST_LIST_EXPANDED_GROUPS_STORAGE_KEY =
  "fineshell.host-list-expanded-groups";

export function collectExpandableHostGroupKeys(rows: HostTableRow[]) {
  const keys: string[] = [];
  const visit = (items: HostTableRow[]) => {
    for (const row of items) {
      if (row.type !== "group") continue;
      if (row.children.length > 0) keys.push(row.id);
      visit(row.children);
    }
  };
  visit(rows);
  return keys;
}

export function resolveExpandedHostGroupKeys(
  storedKeys: string[],
  availableKeys: string[],
) {
  const available = new Set(availableKeys);
  return [...new Set(storedKeys)].filter((key) => available.has(key));
}

function sanitizeExpandedHostGroupKeys(value: unknown) {
  if (!Array.isArray(value)) return [];
  const seen = new Set<string>();
  const keys: string[] = [];
  for (const item of value) {
    if (typeof item !== "string" || !item || seen.has(item)) continue;
    seen.add(item);
    keys.push(item);
  }
  return keys;
}

export function readExpandedHostGroupKeys(
  storage?: Pick<Storage, "getItem"> | null,
) {
  try {
    const target = storage ?? window.localStorage;
    const raw = target.getItem(HOST_LIST_EXPANDED_GROUPS_STORAGE_KEY);
    if (!raw) return [];
    return sanitizeExpandedHostGroupKeys(JSON.parse(raw));
  } catch {
    return [];
  }
}

export function persistExpandedHostGroupKeys(
  keys: string[],
  storage?: Pick<Storage, "setItem"> | null,
) {
  try {
    const target = storage ?? window.localStorage;
    target.setItem(
      HOST_LIST_EXPANDED_GROUPS_STORAGE_KEY,
      JSON.stringify(sanitizeExpandedHostGroupKeys(keys)),
    );
  } catch {
    // 受限 WebView 可能拒绝访问 localStorage，此时退化为不持久化展开状态。
  }
}
