// An optional preparation is offered only by its command handler. Visibility
// and scope changes can retire an offer, never issue or replay one.
import { useLayoutEffect, useRef, useState } from "react";
import { readWorkspaceView } from "./api.js";

export function usePreparation(path, scope, timeoutMs) {
  const delivery = useRef(null);
  const [busy, setBusy] = useState(false);
  useLayoutEffect(() => {
    const cancel = () => {
      delivery.current?.abort();
      delivery.current = null;
    };
    const visibility = () => {
      if (document.hidden) {
        cancel();
        setBusy(false);
      }
    };
    setBusy(false);
    document.addEventListener("visibilitychange", visibility);
    return () => {
      document.removeEventListener("visibilitychange", visibility);
      cancel();
    };
  }, [path, scope]);

  async function offer(data, failed) {
    if (document.hidden || delivery.current) return;
    const request = new AbortController();
    delivery.current = request;
    setBusy(true);
    try {
      await readWorkspaceView(path, request.signal, { key: path + "/prepare", data, timeoutMs });
    } catch (error) {
      if (!request.signal.aborted) failed(error);
    } finally {
      if (delivery.current === request) {
        delivery.current = null;
        setBusy(false);
      }
    }
  }
  return { busy, offer };
}
