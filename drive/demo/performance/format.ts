export const profiles: Record<string, string> = {
  "split-fiber": "Fiber · split",
  "split-remote": "Distant · split",
  local: "Local",
  fiber: "Fiber",
  home: "Home",
  remote: "Distant",
  mobile: "Mobile",
  nfs: "Local NFS",
};

export const median = (xs: number[]) => {
  if (!xs.length || !xs.every(Number.isFinite)) throw new Error("Missing measurement");
  const sorted = [...xs].sort((a, b) => a - b);
  return (sorted[(xs.length - 1) >> 1] + sorted[xs.length >> 1]) / 2;
};

export const fmt = (n: number, digits = 1) =>
  n.toLocaleString("en-US", { maximumFractionDigits: digits });
export const sig = (n: number, digits = 3) =>
  n.toLocaleString("en-US", { maximumSignificantDigits: digits });
export function clock(sec: number) {
  if (sec < 1) return fmt(sec * 1000, 0) + " ms";
  if (sec < 60) return fmt(sec, 2) + " s";
  const seconds = Math.round(sec);
  return Math.floor(seconds / 60) + "m " + (seconds % 60) + "s";
}
export const size = (n: number) =>
  n >= 1e15
    ? sig(n / 1e15) + " PB"
    : n >= 1e12
      ? sig(n / 1e12) + " TB"
      : n >= 1e9
        ? sig(n / 1e9) + " GB"
        : n >= 1e6
          ? sig(n / 1e6) + " MB"
          : n >= 1e3
            ? sig(n / 1e3) + " kB"
            : fmt(n, 0) + " B";

export const difference = (change: number) => Math.abs(change) < 0.05 ? "0%" :
  (change < 0 ? "−" : "+") + fmt(Math.abs(change)) + "%";
