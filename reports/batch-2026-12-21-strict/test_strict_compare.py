#!/usr/bin/env python3
"""Self-tests for the strict comparator (pytest-free, stdlib unittest)."""

import unittest

import strict_compare as strict


class StrictCompareTest(unittest.TestCase):
    def test_whitespace_and_decoration_are_not_content(self):
        gt = "## 标题\n\n**一、项目概况** 正文。\n\n1. 第一项\n"
        out = "标题\n\n一、项目概况正文。\n\n1.第一项\n"
        self.assertTrue(strict.compare_document(gt, out)["pass"])

    def test_punctuation_is_content(self):
        gt = "**九、段落与行合并**\n"
        out = "九段落与行合并\n"
        result = strict.compare_document(gt, out)
        self.assertFalse(result["pass"])
        self.assertEqual(result["body"]["expected"], "、")
        self.assertEqual(result["body"]["actual"], "段")

    def test_sentence_stop_versus_zero(self):
        result = strict.compare_document("旋转还原。旋转页", "旋转还原0旋转页")
        self.assertFalse(result["pass"])
        self.assertEqual(result["body"]["expected"], "。")
        self.assertEqual(result["body"]["actual"], "0")

    def test_em_dash_in_a_table_cell(self):
        gt = "| 5 | 合计 | 263 | — | 含税 |\n|---|---|---|---|---|\n| a | b | c | d | e |\n"
        out = "| 5 | 合计 | 263 | 一 | 含税 |\n|---|---|---|---|---|\n| a | b | c | d | e |\n"
        result = strict.compare_document(gt, out)
        self.assertFalse(result["pass"])
        self.assertEqual(result["tables"]["kind"], "cell")
        self.assertEqual(result["tables"]["expected"], "—")
        self.assertEqual(result["tables"]["actual"], "一")

    def test_missing_table_is_reported(self):
        gt = "| 序号 | 项目 |\n|---|---|\n| 1 | 文档 |\n"
        out = "序号项目\n"
        result = strict.compare_document(gt, out)
        self.assertFalse(result["pass"])
        self.assertEqual(result["tables"]["kind"], "table_count")
        self.assertEqual(result["tables"]["actual"], 0)

    def test_cell_counts_must_match(self):
        gt = "| a | b | c |\n|---|---|---|\n"
        out = "| a | b |\n|---|---|\n"
        result = strict.compare_document(gt, out)
        self.assertEqual(result["tables"]["kind"], "cell_count")

    def test_page_extraction_skips_the_preamble(self):
        gt = "# GT\n\n说明不是正文。\n\n## 第 1 页\n\n正文一\n\n## 第 2 页\n\n正文二\n"
        pages = strict.load_gt_pages(gt)
        self.assertEqual(set(pages), {1, 2})
        result = strict.compare_page(pages[1], "正文一\n")
        self.assertTrue(result["pass"], result)
        self.assertFalse(strict.compare_page(pages[1], "正文二")["pass"])

    def test_first_diff_points_at_the_character(self):
        result = strict.compare_document("甲乙丙", "甲乙丁")
        self.assertEqual(result["body"]["index"], 2)
        self.assertEqual(result["body"]["expected"], "丙")
        self.assertEqual(result["body"]["actual"], "丁")


if __name__ == "__main__":
    unittest.main()
