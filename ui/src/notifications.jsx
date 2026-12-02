import React, { createContext, useContext, useRef, useState } from "react";
import { Toast } from "@tempo-v2/core-components";

const NotificationActions = createContext(null);
const NotificationState = createContext(null);

export function Notifications({ children }) {
  const sequence = useRef(0);
  const surface = useRef("page");
  const [notification, setNotification] = useState(null);
  const [actions] = useState(() => ({
    notify(message, holdMs) {
      const id = ++sequence.current;
      setNotification({ id, message, holdMs, surface: surface.current });
      return id;
    },
    dismiss(id) {
      setNotification(current => current?.id === id ? null : current);
    },
    showOn(nextSurface) {
      if (surface.current === nextSurface) return;
      surface.current = nextSurface;
      setNotification(null);
    },
  }));
  return <NotificationActions value={actions}>
    <NotificationState value={notification}>{children}</NotificationState>
  </NotificationActions>;
}

export function useNotifications() {
  return useContext(NotificationActions);
}

export function ToastOutlet({ surface }) {
  const notification = useContext(NotificationState);
  const { dismiss } = useNotifications();
  return <Toast notification={notification?.surface === surface ? notification : null} onDismiss={dismiss} />;
}
