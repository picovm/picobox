# pandas and matplotlib render a chart to a PNG, headless (Agg).
import hashlib, io
import matplotlib
matplotlib.use("Agg")
import matplotlib.pyplot as plt
import pandas as pd

df = pd.DataFrame({"x": range(10), "y": [i * i for i in range(10)]})
print(df.describe().loc["mean"].to_dict())
ax = df.plot(x="x", y="y", title="squares")
buf = io.BytesIO()
ax.figure.savefig(buf, format="png", dpi=50)
png = buf.getvalue()
print(png[:8], len(png), hashlib.sha256(png).hexdigest()[:16])
