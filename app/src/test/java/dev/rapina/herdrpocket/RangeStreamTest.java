package dev.rapina.herdrpocket;

import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import org.junit.Test;
import static org.junit.Assert.assertEquals;

public class RangeStreamTest {
    private static String rest(InputStream in) throws IOException {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        byte[] buffer = new byte[4];
        for (int n; (n = in.read(buffer)) != -1; ) out.write(buffer, 0, n);
        return out.toString("UTF-8");
    }

    private static InputStream body(String text) {
        return new ByteArrayInputStream(text.getBytes(StandardCharsets.UTF_8)) {
            @Override public int available() { return 3; }
        };
    }

    @Test public void readsTheStartOfARangeAfterWebViewSkipsToIt() throws IOException {
        InputStream in = new RangeStream(body("FGHIJ"), 5);
        assertEquals(0, in.available());
        assertEquals(3, in.skip(3));
        assertEquals(2, in.skip(10));
        assertEquals(3, in.available());
        assertEquals("FGHIJ", rest(in));
    }

    @Test public void skipsInTheBodyOnceTheRangeStartIsPassed() throws IOException {
        InputStream in = new RangeStream(body("FGHIJ"), 2);
        assertEquals(2, in.skip(2));
        assertEquals(2, in.skip(2));
        assertEquals("HIJ", rest(in));
    }

    @Test public void aWholeFileIsLeftAlone() throws IOException {
        InputStream in = new RangeStream(body("ABC"), 0);
        assertEquals(3, in.available());
        assertEquals(1, in.skip(1));
        assertEquals("BC", rest(in));
    }

    @Test public void findsTheFirstByteOfARange() {
        assertEquals(46628864L, RangeStream.start("bytes=46628864-"));
        assertEquals(100L, RangeStream.start("bytes=100-199"));
        assertEquals(0L, RangeStream.start("bytes=-500"));
        assertEquals(0L, RangeStream.start("bytes=1-2,5-6"));
        assertEquals(0L, RangeStream.start("bytes=99999999999999999999-"));
        assertEquals(0L, RangeStream.start(null));
    }
}
