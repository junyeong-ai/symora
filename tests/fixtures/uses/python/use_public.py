from pkg import PublicBase, Item as I  # @Base =Item


class Mine(PublicBase):  # @Base <Base
    pass


I(1).cost()  # @Item =cost
