/**
 * 可见空间列表
 *
 * 顶栏的空间切换器、空间列表页、各处「空间是否存在」的校验都要它，所以放一个
 * 模块级缓存：同一份数据不重复拉。写操作后调 `refreshNamespaces()` 显式失效。
 */

import { useCallback, useEffect, useState } from "react";

import type { NamespaceListResponse, NamespaceView } from "#/bindings";
import { API_PREFIX } from "@/infra/env";
import { errorMessage, getJson } from "@/infra/http";

let cache: NamespaceView[] | null = null;
let inflight: Promise<NamespaceView[]> | null = null;
const listeners = new Set<(list: NamespaceView[]) => void>();

function publish(list: NamespaceView[]): NamespaceView[] {
  cache = list;
  for (const listener of listeners) listener(list);
  return list;
}

async function fetchNamespaces(): Promise<NamespaceView[]> {
  if (inflight) return inflight;
  inflight = getJson<NamespaceListResponse>(`${API_PREFIX}/namespaces`)
    .then((response) => publish(response.namespaces))
    .finally(() => {
      inflight = null;
    });
  return inflight;
}

/** 让缓存失效并重拉（建空间、删空间后调用） */
export function refreshNamespaces(): void {
  cache = null;
  void fetchNamespaces().catch(() => {
    // 失败就让调用方下次再试；这里不弹 toast，避免刷屏
  });
}

export function useNamespaces() {
  const [list, setList] = useState<NamespaceView[] | null>(cache);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let alive = true;
    listeners.add(setList);
    if (cache) {
      setList(cache);
    } else {
      fetchNamespaces()
        .then((data) => {
          if (alive) setList(data);
        })
        .catch((err) => {
          if (alive) setError(errorMessage(err));
        });
    }
    return () => {
      alive = false;
      listeners.delete(setList);
    };
  }, []);

  /**
   * 手动刷新并**把结果交回调用方**：列表页需要知道「这次刷新成功还是失败」，
   * 失败时保留上一次的列表、只在表格上方提示，不能把整页变成错误页。
   */
  const refresh = useCallback(async (): Promise<NamespaceView[]> => {
    setError(null);
    try {
      return await fetchNamespaces();
    } catch (err) {
      setError(errorMessage(err));
      throw err;
    }
  }, []);

  return { namespaces: list, error, refresh };
}
