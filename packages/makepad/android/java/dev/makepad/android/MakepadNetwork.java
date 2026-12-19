package dev.makepad.android;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.URL;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;

class HttpResponse {
    private int statusCode;
    private String headers;
    private byte[] body;

    public HttpResponse(int statusCode, String headers, byte[] body) {
        this.statusCode = statusCode;
        this.headers = headers;
        this.body = body;
    }

    public int getStatusCode() {
        return statusCode;
    }

    public String getHeaders() {
        return headers;
    }

    public byte[] getBody() {
        return body;
    }
}

public class MakepadNetwork {

    public MakepadNetwork() {
    }

    public CompletableFuture<HttpResponse> performHttpRequest(String url, String method, String headers, byte[] body) {
        return CompletableFuture.supplyAsync(() -> {
            HttpURLConnection connection = null;

            try {
                URL urlObj = new URL(url);
                connection = (HttpURLConnection) urlObj.openConnection();
                connection.setRequestMethod(method);

                String[] headerPairs = headers.split("\r\n");

                for (String headerPair : headerPairs) {
                    int separator = headerPair.indexOf(':');
                    if (separator > 0) {
                        String key = headerPair.substring(0, separator).trim();
                        String value = headerPair.substring(separator + 1).trim();
                        connection.setRequestProperty(key, value);
                    }
                }

                if (body != null) {
                    connection.setDoOutput(true);
                    try (OutputStream outputStream = connection.getOutputStream()) {
                        outputStream.write(body);
                    }
                }

                int statusCode = connection.getResponseCode();

                try (InputStream stream = statusCode >= 400
                        ? connection.getErrorStream() : connection.getInputStream()) {
                    byte[] responseBody = stream == null ? new byte[0] : readBytesFromStream(stream);
                    String responseHeaders = getHeadersAsString(connection.getHeaderFields());
                    return new HttpResponse(statusCode, responseHeaders, responseBody);
                }
            } catch (IOException e) {
                throw new RuntimeException(e);
            } finally {
                if (connection != null) {
                    connection.disconnect();
                }
            }
        });
    }

    private byte[] readBytesFromStream(InputStream inputStream) throws IOException {
        ByteArrayOutputStream outputStream = new ByteArrayOutputStream();
        byte[] buffer = new byte[4096];
        int bytesRead;
        while ((bytesRead = inputStream.read(buffer)) != -1) {
            outputStream.write(buffer, 0, bytesRead);
        }
        return outputStream.toByteArray();
    }

    private String getHeadersAsString(Map<String, List<String>> headers) {
        StringBuilder sb = new StringBuilder();
        for (Map.Entry<String, List<String>> entry : headers.entrySet()) {
            String key = entry.getKey();
            if (key == null) continue; // HttpURLConnection's status line
            List<String> values = entry.getValue();
            for (String value : values) {
                sb.append(key).append(": ").append(value).append("\r\n");
            }
        }
        return sb.toString();
    }
}