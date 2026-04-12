import {
  CartesianGrid,
  Legend,
  Line,
  LineChart,
  ResponsiveContainer,
  Tooltip,
  XAxis,
  YAxis,
} from "recharts";

export type JointSample = {
  t: number;
  pos: number[];
  vel: number[];
  eff: number[];
};

const PALETTE = [
  "#7c9cff",
  "#69db7c",
  "#ffd43b",
  "#ff8787",
  "#da77f2",
  "#4dabf7",
  "#96f2d7",
];

type Props = {
  names: string[];
  samples: JointSample[];
};

/** Build rows for Recharts: x = sample index, one key per joint per series. */
function toChartRows(names: string[], samples: JointSample[]) {
  return samples.map((s, idx) => {
    const row: Record<string, number | string> = {
      x: idx,
      time: s.t,
    };
    const n = names.length;
    for (let j = 0; j < n; j++) {
      const label = names[j] ?? `j${j}`;
      row[`p:${label}`] = s.pos[j] ?? 0;
      row[`v:${label}`] = s.vel[j] ?? 0;
      row[`e:${label}`] = s.eff[j] ?? 0;
    }
    return row;
  });
}

function JointChartBlock({
  title,
  names,
  rows,
  keyPrefix,
}: {
  title: string;
  names: string[];
  rows: Record<string, number | string>[];
  keyPrefix: "p" | "v" | "e";
}) {
  const prefix = keyPrefix === "p" ? "p:" : keyPrefix === "v" ? "v:" : "e:";
  const unit =
    keyPrefix === "p" ? "rad" : keyPrefix === "v" ? "rad/s" : "unit";

  if (rows.length === 0) {
    return (
      <div className="chart-block chart-block--empty">
        <h3>{title}</h3>
        <span className="placeholder">No samples yet</span>
      </div>
    );
  }

  return (
    <div className="chart-block">
      <h3>
        {title} <span className="chart-unit">({unit})</span>
      </h3>
      <div className="chart-wrap">
        <ResponsiveContainer width="100%" height="100%">
          <LineChart data={rows} margin={{ top: 8, right: 16, left: 0, bottom: 0 }}>
            <CartesianGrid stroke="#2a2a38" strokeDasharray="3 3" />
            <XAxis
              dataKey="x"
              tick={{ fill: "#8a8aaa", fontSize: 11 }}
              label={{ value: "sample #", position: "insideBottom", offset: -4, fill: "#666" }}
            />
            <YAxis tick={{ fill: "#8a8aaa", fontSize: 11 }} width={48} />
            <Tooltip
              contentStyle={{
                background: "#1a1a22",
                border: "1px solid #2e2e3c",
                borderRadius: 6,
              }}
            />
            <Legend wrapperStyle={{ fontSize: 12 }} />
            {names.map((name, j) => (
              <Line
                key={`${keyPrefix}-${name}-${j}`}
                type="monotone"
                dataKey={`${prefix}${name}`}
                name={name}
                stroke={PALETTE[j % PALETTE.length]}
                dot={false}
                strokeWidth={1.5}
                isAnimationActive={false}
              />
            ))}
          </LineChart>
        </ResponsiveContainer>
      </div>
    </div>
  );
}

export function JointCharts({ names, samples }: Props) {
  const rows = toChartRows(names, samples);
  return (
    <div className="joint-charts">
      <JointChartBlock title="Position" names={names} rows={rows} keyPrefix="p" />
      <JointChartBlock title="Velocity" names={names} rows={rows} keyPrefix="v" />
      <JointChartBlock title="Effort" names={names} rows={rows} keyPrefix="e" />
    </div>
  );
}
