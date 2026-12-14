import React from "react";
import { formatTimestamp } from "../lib/datetime";

export function QueueAge({ createdAt }: { createdAt: string }) {
  const queuedAt = Date.parse(createdAt);
  const [now, setNow] = React.useState(Date.now);
  React.useEffect(() => {
    if (!Number.isFinite(queuedAt)) return;
    setNow(Date.now());
    const interval = window.setInterval(() => setNow(Date.now()), 10_000);
    return () => window.clearInterval(interval);
  }, [queuedAt]);

  if (!Number.isFinite(queuedAt) || now < queuedAt) return <span>Queue age unavailable</span>;

  const elapsedMinutes = Math.floor((now - queuedAt) / 60_000);
  const hours = Math.floor(elapsedMinutes / 60);
  const minutes = elapsedMinutes % 60;
  const age = hours > 0 ? `${hours}h ${minutes}m` : minutes > 0 ? `${minutes}m` : "less than 1m";
  return <time dateTime={createdAt} title={formatTimestamp(createdAt)}>Queued for {age}</time>;
}
