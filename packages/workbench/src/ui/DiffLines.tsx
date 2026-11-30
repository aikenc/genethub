export function DiffLines({ text }: { text: string }) {
  return text.split("\n").map((line, index) => {
    const tone = line.startsWith("+") && !line.startsWith("+++")
      ? "text-ok"
      : line.startsWith("-") && !line.startsWith("---")
        ? "text-danger"
        : line.startsWith("@@") ? "text-accent" : "text-muted";
    return <div key={index} className={tone}>{line || " "}</div>;
  });
}
