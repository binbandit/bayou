interface BayouMarkProps {
  className?: string;
  primaryColor?: string;
  shadowColor?: string;
}

export function BayouMark({
  className = "size-6 shrink-0",
  primaryColor = "currentColor",
  shadowColor = "#157F6B",
}: BayouMarkProps) {
  return (
    <svg
      className={className}
      viewBox="0 0 256 256"
      fill="none"
      aria-hidden="true"
    >
      <path
        d="M 78 227 C 94 227, 105 218, 109 201 C 117 164, 142 138, 175 113 C 193 99, 206.8 74.3, 215.6 50.9 L 198 48 C 188 70, 175 86, 156 101 C 122 127, 94 157, 83 202 L 78 227 Z"
        fill={shadowColor}
      />
      <g color={primaryColor}>
        <path
          d="M 78.7 115.0 C 88.9 123.0, 86.7 137.2, 79.5 149.5 L 106 146 L 104 114 Z"
          fill="currentColor"
        />
        <path
          d="M 102.4 98.4 C 109.1 104.8, 116.1 106.1, 122.8 100.6 L 128 118 L 98 114 Z"
          fill="currentColor"
        />
        <g stroke="currentColor" strokeLinecap="round" strokeLinejoin="round">
          <path
            d="M 78 209 C 86 155, 116 127, 152 101 C 176 83, 192 65, 200 41"
            strokeWidth="36"
          />
          <path d="M 109 133 C 100 109, 78 93, 46 85" strokeWidth="28" />
        </g>
      </g>
    </svg>
  );
}
