import { useEffectEvent, useLayoutEffect, useRef, useState } from "react";
import { subscribeStudyPeer, visibleRead } from "./api.js";
import { studyRead } from "./study_reads.js";
import { decodeStudyReply } from "./study_reply.js";

// A result, a played prefix or a guide is permission to show one issued
// activity. Peer transitions retire that permission even during delivery.
// GET Current has no authority to advance, grade, or settle a journal.
export function useStudyVisibility(card, suspended, receive, noteOpen = false) {
  const revision = useRef(0);
  const confirmed = useRef(0);
  const [change, setChange] = useState(0);
  const [message, setMessage] = useState("");
  const replace = useEffectEvent(receive);
  const detailed = Boolean((card && noteOpen) || card?.result || card?.puzzle?.result || card?.puzzle?.step ||
    card?.opening || card?.contrast);
  useLayoutEffect(() => {
    const retire = () => {
      setChange(++revision.current);
      setMessage("Checking the current exercise…");
    };
    const stop = subscribeStudyPeer(retire);
    document.addEventListener("visibilitychange", retire);
    if (document.hidden) retire();
    return () => {
      stop();
      document.removeEventListener("visibilitychange", retire);
    };
  }, []);

  useLayoutEffect(() => {
    if (!detailed || suspended || document.hidden) return;
    // Freshly issued content needs no second read. A missed hint is bounded
    // by the visible poll, which leaves unchanged boards and drafts alone.
    let fresh = change === confirmed.current;
    return visibleRead(async signal => {
      if (change !== revision.current) return;
      if (fresh) { fresh = false; return; }
      try {
        const next = decodeStudyReply(await studyRead("study", signal), card.dataset);
        if (signal.aborted || change !== revision.current || !replace(card, next)) return;
        confirmed.current = change;
        setMessage("");
      } catch {
        if (!signal.aborted && change === revision.current) setMessage("Reconnecting to Study…");
      }
    }, 5000);
  }, [card, detailed, suspended, change]);

  return { withheld: detailed && Boolean(message), message,
    retired: () => document.hidden || revision.current !== confirmed.current };
}
