from hub import fetch

one = fetch()
one.price  # =price
getattr(one, "cost")()  # =cost
getattr(fetch(), "cost")()  # ?cost
