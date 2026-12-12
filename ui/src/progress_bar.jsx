import React from "react";

export function ProgressBar({ label, value, max = 100 }) {
  const id = React.useId();
  return <div className="progress-bar">
    <div role="status"><label htmlFor={id}>{label}</label></div>
    <progress id={id} max={max} value={value} />
  </div>;
}
