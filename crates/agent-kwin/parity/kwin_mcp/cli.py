from kwin_mcp._binary import run
from kwin_mcp._internal import missing

__getattr__ = missing(__name__)


def main() -> None:
    run("repl")


if __name__ == "__main__":
    main()
