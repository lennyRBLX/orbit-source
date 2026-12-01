import "./game-card-hover.css";

export function GameCardHover({ title, platforms }: { title: string; platforms: string[] }) {
  return (
    <span className="game-card-hover" aria-hidden="true">
      <span className="game-card-platforms">
        {platforms.map((platform) =>
          platform === "PS4" || platform === "PS5" ? (
            <img
              key={platform}
              src={`/platforms/${platform.toLowerCase()}.svg`}
              width={68}
              height={29}
              alt={platform}
            />
          ) : (
            <span key={platform}>{platform}</span>
          ),
        )}
      </span>
      <span className="game-card-hover-title">
        <bdi>{title}</bdi>
      </span>
    </span>
  );
}
