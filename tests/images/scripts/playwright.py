# Playwright drives headless Chromium as a browsing assistant does: open a
# page, run its script, read the DOM, fill a form, and take a screenshot
# (its size: pixels may differ with the CPU Skia draws on).
import struct
from playwright.sync_api import sync_playwright

page_html = """<h1>Orders</h1><ul id=l></ul>
<input id=q><button onclick="r.textContent = 'hello ' + q.value">go</button><p id=r></p>
<script>for (const n of [6, 7]) l.innerHTML += '<li>' + n * 7</script>"""
with sync_playwright() as p:
    browser = p.chromium.launch()
    page = browser.new_page(viewport={"width": 320, "height": 200})
    page.goto("data:text/html," + page_html)
    print(page.inner_text("h1"), page.locator("li").all_inner_texts())
    page.fill("#q", "world")
    page.click("button")
    print(page.inner_text("#r"))
    png = page.screenshot()
    print(png[:4], struct.unpack(">II", png[16:24]))
    browser.close()
