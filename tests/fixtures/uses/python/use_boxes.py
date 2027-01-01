from pkg import boxed  # =boxed >unseal

one = boxed()  # =boxed
one.filling  # =filling
one.lid  # =lid
one.unseal()  # =unseal
one.unseal  # =unseal
one.weigh  # =weigh


def each() -> None:  # >unseal >weigh
    [one.unseal() for _ in range(2)]  # =unseal
    one.weigh()  # =weigh
    boxed().filling  # =boxed ~filling
