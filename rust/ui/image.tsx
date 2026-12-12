export default function Image({ fill, priority, unoptimized, style, src, ...props }) {
  if (src === "/providers/opencode.png") src = "/providers/opencode.svg";
  return (
    <img
      {...props}
      src={src?.src ?? src}
      style={
        fill ? { position: "absolute", inset: 0, width: "100%", height: "100%", ...style } : style
      }
    />
  );
}
