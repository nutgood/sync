"""Build sample Office files in the private recording folder."""

from pathlib import Path
import os

from docx import Document
from openpyxl import Workbook
from openpyxl.styles import Font, PatternFill
from pptx import Presentation
from pptx.dml.color import RGBColor
from pptx.util import Inches, Pt

samples = Path(os.environ["DRIVE_FILM"]) / "samples"
samples.mkdir(parents=True, exist_ok=True)

doc = Document()
doc.add_heading("North Shore field notes", 0)
doc.add_paragraph("OCEAN MONITORING  /  DECEMBER")
doc.add_heading("Where the river meets the sea", 1)
doc.add_paragraph(
    "Tide pools held anemones, small crabs and tiny fish. The salinity fell after two days of rain. "
    "We recorded the morning temperature at both sites before sunrise."
)
table = doc.add_table(rows=0, cols=3)
table.style = "Colorful List Accent 1"
for row in [
    ["Site", "Temperature", "Salinity"],
    ["East dock", "14.9 °C", "31 ppt"],
    ["Low pier", "13.2 °C", "28 ppt"],
]:
    for value, cell in zip(row, table.add_row().cells):
        cell.text = value
doc.add_heading("Next visit", 1)
doc.add_paragraph("Confirm the tide table for the morning of January 12.", style="List Bullet")
doc.add_paragraph("Bring replacement probes and a second sample jar.", style="List Bullet")
doc.add_page_break()
doc.add_heading("Appendix", 0)
doc.add_paragraph("Monthly transect counts and field data are in the attached workbook.")
doc.save(samples / "Field notes.docx")

book = Workbook()
sheet = book.active
sheet.title = "Readings"
sheet.column_dimensions["A"].width = 23
sheet.column_dimensions["B"].width = 15
for values in [["Site", "Count"], ["Marsh", 32], ["Cove", 41], ["Total", "=SUM(B2:B3)"]]:
    sheet.append(values)
for row in sheet.rows:
    top = row[0].row == 1
    for cell in row:
        cell.font = Font(name="Calibri", size=13, color="FFFFFF" if top else "143959", bold=top or cell.row == 4)
        cell.fill = PatternFill("solid", fgColor="24589A" if top else ("DDEBFB" if cell.row == 4 else "F3F8FC"))
    sheet.row_dimensions[row[0].row].height = 26
book.save(samples / "Tide pools.xlsx")

deck = Presentation()
deck.slide_width = Inches(12)
deck.slide_height = Inches(6.75)
for title, caption, background in [
    ("A year on the coast", "The field program", "102F4A"),
    ("Northern transects", "32 samples from the marsh", "085D64"),
    ("The spring survey", "Volunteer training day", "214E9B"),
]:
    slide = deck.slides.add_slide(deck.slide_layouts[6])
    fill = slide.background.fill
    fill.solid()
    fill.fore_color.rgb = RGBColor.from_string(background)
    for text, y, size, color in [(title, 2.4, 48, "FFFFFF"), (caption, 3.55, 26, "AFE5F7")]:
        box = slide.shapes.add_textbox(Inches(0.96), Inches(y), Inches(10), Inches(1))
        paragraph = box.text_frame.paragraphs[0]
        paragraph.text = text
        paragraph.font.name = "Calibri"
        paragraph.font.bold = size > 30
        paragraph.font.size = Pt(size)
        paragraph.font.color.rgb = RGBColor.from_string(color)
deck.save(samples / "Field program.pptx")
