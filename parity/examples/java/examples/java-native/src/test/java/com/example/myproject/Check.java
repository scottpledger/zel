package com.example.myproject;

import java.io.ByteArrayOutputStream;
import java.io.PrintStream;
import java.nio.charset.StandardCharsets;

/** Self-contained test (no JUnit): exits non-zero on mismatch. */
public class Check {
  public static void main(String[] args) throws Exception {
    ByteArrayOutputStream bytes = new ByteArrayOutputStream();
    Greeter.out = new PrintStream(bytes, true, "UTF-8");
    Greeter.main("toto");
    String got = new String(bytes.toByteArray(), StandardCharsets.UTF_8).trim();
    if (!got.equals("Hello toto")) {
      System.err.println("unexpected greeting: " + got);
      System.exit(1);
    }
  }
}
