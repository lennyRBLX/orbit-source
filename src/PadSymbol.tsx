// Face buttons use a white disc and black glyph.
export function PadSymbol({
  name,
}: {
  name: "cross" | "circle" | "triangle" | "square" | "L1" | "R1";
}) {
  if (name === "L1" || name === "R1") {
    return <kbd className="pad-symbol pad-shoulder">{name}</kbd>;
  }
  return (
    <svg
      viewBox="0 0 28 28"
      width="28"
      height="28"
      aria-hidden="true"
      className="pad-symbol"
    >
      <circle cx="14" cy="14" r="13" fill="currentColor" />
      <g
        fill="none"
        stroke="#080808"
        strokeWidth="1.8"
        strokeLinecap="round"
        strokeLinejoin="round"
      >
        {name === "cross" ? (
          <path d="m9 9 10 10M9 19 19 9" />
        ) : name === "circle" ? (
          <circle cx="14" cy="14" r="6" />
        ) : name === "triangle" ? (
          <path d="m14 7 7 13H7Z" />
        ) : (
          <path d="M8.5 8.5h11v11h-11Z" />
        )}
      </g>
    </svg>
  );
}
