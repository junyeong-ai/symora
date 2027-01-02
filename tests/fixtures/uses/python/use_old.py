import sys
from pkg.core import make  # =make

if sys.version_info < (3, 9):
    make().cost()  # =make ~cost


def of_nothing(n: int) -> None:
    if n is None:
        make().price  # =make ~price
