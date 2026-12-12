# A Jupyter kernel (ipykernel, over ZeroMQ on loopback) runs a cell, as a
# code interpreter does.
from jupyter_client.manager import start_new_kernel

km, kc = start_new_kernel(kernel_name="python3")
msgs = []
kc.execute_interactive("import math\nprint(math.factorial(10))\n6 * 7", output_hook=msgs.append)
for m in msgs:
    if m["msg_type"] == "stream":
        print("stream", m["content"]["text"], end="")
    elif m["msg_type"] == "execute_result":
        print("result", m["content"]["data"]["text/plain"])
kc.stop_channels()
km.shutdown_kernel(now=True)
