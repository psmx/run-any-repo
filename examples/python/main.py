"""A tiny, offline report for the Run Any Repo example."""
import json
from pathlib import Path


def main():
    data = json.loads(Path(__file__).with_name("distances.json").read_text(encoding="utf-8"))
    print("Run Any Repo • Python")
    print(f"{len(data)} routes, {sum(data.values())} km in total.")
    print(f"Longest route: {max(data, key=data.get)}.")


if __name__ == "__main__":
    main()
