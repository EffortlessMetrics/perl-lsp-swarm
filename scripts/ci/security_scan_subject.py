"""Resolve the exact group and its cumulative delta against protected main."""
import os

from scripts.ci.group_pr_portfolio import protected_main, require, subject


def main():
    base, group, identity = subject()
    require(os.environ["GITHUB_REPOSITORY"] == "EffortlessMetrics/perl-lsp-swarm"
            and os.environ["GITHUB_REPOSITORY_ID"] == "1244101844"
            and os.environ["GITHUB_WORKFLOW_SHA"] == group
            and os.environ["GITHUB_WORKFLOW_REF"] == (os.environ["GITHUB_REPOSITORY"] +
                "/.github/workflows/native-pr-contracts.yml@" + os.environ["GITHUB_REF"]), "wrong native repository or workflow source")
    protected = protected_main(base)
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
        print("protected=" + protected, file=output)
        print("subject=" + identity, file=output)


if __name__ == "__main__":
    main()
